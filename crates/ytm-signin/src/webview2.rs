//! The WebView2 view. Everything runs on the UI thread; creation completes
//! through that thread's message loop, so nothing here blocks.
//!
//! The loader DLL is loaded by full path on the first sign-in, never at start.
//! No browser arguments are passed, so the sandbox, site isolation,
//! SmartScreen and certificate checks are WebView2's defaults.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DownloadStartingEventHandler, ExecuteScriptCompletedHandler, GetCookiesCompletedHandler,
    MoveFocusRequestedEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, ProcessFailedEventHandler, SourceChangedEventHandler,
    WebResourceRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_CLIPCHILDREN,
};
use windows::core::{BOOL, HRESULT, HSTRING, Interface, PCWSTR, PWSTR, s};

use crate::flow::{Export, View, ViewEvent, ViewFactory};
use raw_window_handle::RawWindowHandle;

use crate::{Bounds, HostWindow, policy};

/// The local page of debug builds, for checking window handling without Google.
pub const TEST_PAGE: &str = "about:signin-test";
const TEST_HTML: &str = "<!doctype html><meta charset=utf-8><title>Sign-in window test</title>\
<body style='font:16px sans-serif;padding:24px'><h1>Local test page</h1>\
<p>Resize, move between screens, Tab, minimise, then press Cancel.</p>\
<input placeholder='type here'> <button>Button</button> <a href='https://example.com/'>External link</a>";

/// The three page values; no other part of the page is read.
const CONTEXT_SCRIPT: &str = "(()=>{const g=k=>window.ytcfg&&window.ytcfg.get?window.ytcfg.get(k):null;\
return [g('LOGGED_IN')===true,String(g('SESSION_INDEX')??''),String(g('DELEGATED_SESSION_ID')??'')]})()";

type CreateEnvironment =
    unsafe extern "system" fn(PCWSTR, PCWSTR, *mut c_void, *mut c_void) -> HRESULT;
type GetVersion = unsafe extern "system" fn(PCWSTR, *mut PWSTR) -> HRESULT;

#[derive(Clone, Copy)]
struct Loader {
    create: CreateEnvironment,
    version: GetVersion,
}

fn load() -> Option<Loader> {
    let path = std::env::current_exe().ok()?.with_file_name("WebView2Loader.dll");
    let path = HSTRING::from(path.as_os_str());
    // SAFETY: the DLL we ship, by full path; the two exports have these
    // documented signatures. It stays loaded.
    unsafe {
        let module = LoadLibraryExW(&path, None, LOAD_WITH_ALTERED_SEARCH_PATH).ok()?;
        let create = GetProcAddress(module, s!("CreateCoreWebView2EnvironmentWithOptions"))?;
        let version = GetProcAddress(module, s!("GetAvailableCoreWebView2BrowserVersionString"))?;
        Some(Loader {
            create: std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateEnvironment>(
                create,
            ),
            version: std::mem::transmute::<unsafe extern "system" fn() -> isize, GetVersion>(
                version,
            ),
        })
    }
}

fn runtime_installed(loader: Loader) -> bool {
    let mut version = PWSTR::null();
    // SAFETY: a null folder means the installed runtime; the string is freed.
    let result = unsafe { (loader.version)(PCWSTR::null(), &mut version) };
    result.is_ok() && !take_pwstr(version).is_empty()
}

/// Creates views as children of the main window.
pub struct WebView2Factory {
    parent: isize,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl WebView2Factory {
    /// `None` unless the host window is a Win32 window.
    pub fn new(host: HostWindow) -> Option<Self> {
        let RawWindowHandle::Win32(window) = host.handle else { return None };
        Some(Self { parent: window.hwnd.get(), wake: host.wake })
    }
}

struct Inner {
    parent: isize,
    wake: Arc<dyn Fn() + Send + Sync>,
    controller: Option<ICoreWebView2Controller>,
    core: Option<ICoreWebView2>,
    events: Vec<ViewEvent>,
    bounds: Bounds,
    visible: bool,
    closed: bool,
    /// A creation callback is still to come.
    pending: bool,
    process: Option<isize>,
    test_page: bool,
    background: bool,
}

type Shared = Rc<RefCell<Inner>>;

fn push(shared: &Shared, event: ViewEvent) {
    let wake = {
        let mut inner = shared.borrow_mut();
        inner.events.push(event);
        Arc::clone(&inner.wake)
    };
    wake();
}

fn text(read: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut value = PWSTR::null();
    if read(&mut value).is_err() {
        return String::new();
    }
    take_pwstr(value)
}

impl ViewFactory for WebView2Factory {
    fn create(&self, profile: PathBuf, url: &str, bounds: Bounds) -> Box<dyn View> {
        let shared = Rc::new(RefCell::new(Inner {
            parent: self.parent,
            wake: Arc::clone(&self.wake),
            controller: None,
            core: None,
            events: Vec::new(),
            bounds,
            visible: true,
            closed: false,
            pending: false,
            process: None,
            test_page: cfg!(debug_assertions) && url == TEST_PAGE,
            background: false,
        }));
        match load() {
            Some(loader) if runtime_installed(loader) => {
                if start(&shared, loader, profile, url.to_owned()).is_err() {
                    shared.borrow_mut().pending = false;
                    push(&shared, ViewEvent::Failed);
                }
            }
            Some(_) => push(&shared, ViewEvent::RuntimeMissing),
            None => push(&shared, ViewEvent::Failed),
        }
        Box::new(WebView(shared))
    }
}

fn start(
    shared: &Shared,
    loader: Loader,
    profile: PathBuf,
    url: String,
) -> windows::core::Result<()> {
    let target = Rc::clone(shared);
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |result, environment| {
            let parent = HWND(target.borrow().parent as *mut c_void);
            let created = result.and_then(|()| {
                let environment = environment.ok_or_else(windows::core::Error::empty)?;
                let target = Rc::clone(&target);
                let url = url.clone();
                let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                    move |result, controller| {
                        target.borrow_mut().pending = false;
                        let attached = result.and_then(|()| {
                            let controller = controller.ok_or_else(windows::core::Error::empty)?;
                            attach(&target, controller, &url)
                        });
                        if attached.is_err() {
                            push(&target, ViewEvent::Failed);
                        }
                        Ok(())
                    },
                ));
                // SAFETY: a live window of this thread and a live handler.
                unsafe { environment.CreateCoreWebView2Controller(parent, &done) }
            });
            if created.is_err() {
                target.borrow_mut().pending = false;
                push(&target, ViewEvent::Failed);
            }
            Ok(())
        },
    ));
    let folder = HSTRING::from(profile.as_os_str());
    shared.borrow_mut().pending = true;
    // SAFETY: the loader's documented signature; WebView2 keeps its own
    // reference to the handler.
    unsafe {
        (loader.create)(
            PCWSTR::null(),
            PCWSTR(folder.as_ptr()),
            std::ptr::null_mut(),
            handler.as_raw(),
        )
    }
    .ok()
}

fn attach(
    shared: &Shared,
    controller: ICoreWebView2Controller,
    url: &str,
) -> windows::core::Result<()> {
    // SAFETY (whole function): COM calls on the UI thread that created the
    // objects, with live handlers.
    let (closed, parent, bounds, visible, test_page) = {
        let inner = shared.borrow();
        (inner.closed, inner.parent, inner.bounds, inner.visible, inner.test_page)
    };
    let core = unsafe { controller.CoreWebView2() }?;
    let mut process = 0u32;
    if unsafe { core.BrowserProcessId(&mut process) }.is_ok() {
        shared.borrow_mut().process =
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, process) }.ok().map(|h| h.0 as isize);
    }
    if closed {
        return unsafe { controller.Close() };
    }
    // Keep the native UI's painting out of the child window.
    let parent = HWND(parent as *mut c_void);
    unsafe {
        let style = GetWindowLongPtrW(parent, GWL_STYLE);
        SetWindowLongPtrW(parent, GWL_STYLE, style | WS_CLIPCHILDREN.0 as isize);
    }
    harden(&core)?;
    if shared.borrow().background {
        silence(&core)?;
        low_memory(&core);
    }
    events(shared, &controller, &core)?;
    unsafe {
        controller.SetBounds(rect(bounds))?;
        controller.SetIsVisible(visible)?;
    }
    {
        let mut inner = shared.borrow_mut();
        inner.controller = Some(controller);
        inner.core = Some(core.clone());
    }
    if test_page {
        unsafe { core.NavigateToString(&HSTRING::from(TEST_HTML)) }?;
    } else {
        unsafe { core.Navigate(&HSTRING::from(url)) }?;
    }
    push(shared, ViewEvent::Ready);
    Ok(())
}

/// Turns off everything sign-in does not need.
fn harden(core: &ICoreWebView2) -> windows::core::Result<()> {
    // SAFETY: COM setters on the UI thread.
    unsafe {
        let settings = core.Settings()?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.cast::<ICoreWebView2Settings3>()?.SetAreBrowserAcceleratorKeysEnabled(false)?;
        let settings4 = settings.cast::<ICoreWebView2Settings4>()?;
        // In the app's own profile only, and WebView2 asks before it saves.
        settings4.SetIsPasswordAutosaveEnabled(true)?;
        settings4.SetIsGeneralAutofillEnabled(false)?;
    }
    Ok(())
}

/// Sets `MemoryUsageTargetLevel` to Low on the view nobody sees. Microsoft
/// documents it for inactive views: scripts continue to run (it names keeping
/// connections alive as a use), some memory may be swapped to disk, and it is
/// best effort. A runtime too old for it is left as it is.
fn low_memory(core: &ICoreWebView2) {
    // SAFETY: COM calls on the UI thread.
    unsafe {
        if let Ok(core) = core.cast::<ICoreWebView2_19>() {
            let _ = core.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        }
    }
}

/// For the view nobody sees: no sound, and media is never fetched.
fn silence(core: &ICoreWebView2) -> windows::core::Result<()> {
    let mut token = 0i64;
    // SAFETY: COM calls and a registration on the UI thread.
    unsafe {
        core.cast::<ICoreWebView2_8>()?.SetIsMuted(true)?;
        let environment = core.cast::<ICoreWebView2_2>()?.Environment()?;
        core.AddWebResourceRequestedFilter(
            &HSTRING::from("*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA,
        )?;
        core.AddWebResourceRequestedFilter(
            &HSTRING::from("*://*.googlevideo.com/*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        )?;
        core.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let blocked = environment.CreateWebResourceResponse(
                        None,
                        403,
                        &HSTRING::from("Blocked"),
                        &HSTRING::new(),
                    )?;
                    args.SetResponse(&blocked)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

fn events(
    shared: &Shared,
    controller: &ICoreWebView2Controller,
    core: &ICoreWebView2,
) -> windows::core::Result<()> {
    let mut token = 0i64;
    // SAFETY: COM registrations on the UI thread.
    unsafe {
        let target = Rc::clone(shared);
        core.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let url = text(|out| args.Uri(out));
                let local = target.borrow().test_page && url.starts_with("data:");
                if !local && !policy::allowed(&url) {
                    args.SetCancel(true)?;
                    let mut user = BOOL::default();
                    args.IsUserInitiated(&mut user)?;
                    if user.as_bool() {
                        push(&target, ViewEvent::OpenExternal(url));
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        let target = Rc::clone(shared);
        core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |core, _| {
                if let Some(core) = core {
                    push(&target, ViewEvent::Navigated(text(|out| core.Source(out))));
                }
                Ok(())
            })),
            &mut token,
        )?;
        let target = Rc::clone(shared);
        core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |core, args| {
                let (Some(core), Some(args)) = (core, args) else { return Ok(()) };
                let mut success = BOOL::default();
                args.IsSuccess(&mut success)?;
                if success.as_bool() {
                    push(&target, ViewEvent::Loaded(text(|out| core.Source(out))));
                }
                Ok(())
            })),
            &mut token,
        )?;
        // Popups of the flow stay in this view; clicked links elsewhere go to
        // the default browser.
        let target = Rc::clone(shared);
        core.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |core, args| {
                let (Some(core), Some(args)) = (core, args) else { return Ok(()) };
                args.SetHandled(true)?;
                let url = text(|out| args.Uri(out));
                let mut user = BOOL::default();
                args.IsUserInitiated(&mut user)?;
                if policy::allowed(&url) {
                    core.Navigate(&HSTRING::from(url.as_str()))?;
                } else if user.as_bool() {
                    push(&target, ViewEvent::OpenExternal(url));
                }
                Ok(())
            })),
            &mut token,
        )?;
        core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        core.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        let target = Rc::clone(shared);
        core.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut kind)?;
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                    || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                {
                    push(&target, ViewEvent::Failed);
                }
                Ok(())
            })),
            &mut token,
        )?;
        // Tabbing out of the page returns to the native bar.
        let parent = shared.borrow().parent;
        controller.add_MoveFocusRequested(
            &MoveFocusRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                    let _ = SetFocus(Some(HWND(parent as *mut c_void)));
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Private bytes of every process of the view's browser.
fn private_bytes(core: &ICoreWebView2) -> Option<u64> {
    // SAFETY: COM calls on the UI thread; each handle is closed here, and the
    // counters have the size passed.
    unsafe {
        let environment = core.cast::<ICoreWebView2_2>().ok()?.Environment().ok()?;
        let list = environment.cast::<ICoreWebView2Environment8>().ok()?.GetProcessInfos().ok()?;
        let mut count = 0u32;
        list.Count(&mut count).ok()?;
        let mut total = 0u64;
        for index in 0..count {
            let mut id = 0i32;
            list.GetValueAtIndex(index).ok()?.ProcessId(&mut id).ok()?;
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id as u32)
            else {
                continue;
            };
            let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
            let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            if GetProcessMemoryInfo(process, (&raw mut counters).cast(), size).is_ok() {
                total += counters.PrivateUsage as u64;
            }
            let _ = CloseHandle(process);
        }
        (total > 0).then_some(total)
    }
}

fn rect(bounds: Bounds) -> RECT {
    RECT {
        left: bounds.x,
        top: bounds.y,
        right: bounds.x + bounds.width,
        bottom: bounds.y + bounds.height,
    }
}

struct WebView(Shared);

impl WebView {
    fn controller(&self) -> Option<ICoreWebView2Controller> {
        self.0.borrow().controller.clone()
    }
    fn core(&self) -> Option<ICoreWebView2> {
        self.0.borrow().core.clone()
    }
}

impl View for WebView {
    fn background(&mut self) {
        // Before the controller exists: creation completes through the loop.
        let mut inner = self.0.borrow_mut();
        inner.background = true;
        inner.visible = false;
    }

    fn private_bytes(&mut self) -> Option<u64> {
        private_bytes(&self.core()?)
    }

    fn set_bounds(&mut self, bounds: Bounds) {
        self.0.borrow_mut().bounds = bounds;
        if let Some(controller) = self.controller() {
            // SAFETY: COM calls on the UI thread.
            unsafe {
                let _ = controller.SetBounds(rect(bounds));
                let _ = controller.NotifyParentWindowPositionChanged();
            }
        }
    }

    fn set_visible(&mut self, visible: bool) {
        self.0.borrow_mut().visible = visible;
        if let Some(controller) = self.controller() {
            // SAFETY: COM call on the UI thread.
            let _ = unsafe { controller.SetIsVisible(visible) };
        }
    }

    fn focus(&mut self) {
        if let Some(controller) = self.controller() {
            // SAFETY: COM call on the UI thread.
            let _ = unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
        }
    }

    fn navigate(&mut self, url: &str) {
        if let Some(core) = self.core() {
            // SAFETY: COM call on the UI thread.
            let _ = unsafe { core.Navigate(&HSTRING::from(url)) };
        }
    }

    fn request_export(&mut self) {
        let Some(core) = self.core() else { return };
        let shared = Rc::clone(&self.0);
        let script = ExecuteScriptCompletedHandler::create(Box::new(move |result, json| {
            let context = result.ok().and_then(|()| context(&json));
            match context {
                Some((auth_user, page_id)) => cookies(&shared, auth_user, page_id),
                None => push(&shared, ViewEvent::Exported(None)),
            }
            Ok(())
        }));
        // SAFETY: COM call on the UI thread.
        let _ = unsafe { core.ExecuteScript(&HSTRING::from(CONTEXT_SCRIPT), &script) };
    }

    fn poll(&mut self) -> Vec<ViewEvent> {
        std::mem::take(&mut self.0.borrow_mut().events)
    }

    fn close(&mut self) {
        let controller = {
            let mut inner = self.0.borrow_mut();
            inner.closed = true;
            inner.core = None;
            inner.controller.take()
        };
        if let Some(controller) = controller {
            // SAFETY: COM call on the UI thread.
            let _ = unsafe { controller.Close() };
        }
    }

    fn is_gone(&mut self) -> bool {
        let inner = self.0.borrow();
        !inner.pending
            && inner.process.is_none_or(|process| {
                // SAFETY: a handle we opened and still own.
                unsafe { WaitForSingleObject(HANDLE(process as *mut c_void), 0) == WAIT_OBJECT_0 }
            })
    }
}

impl Drop for WebView {
    fn drop(&mut self) {
        self.close();
        if let Some(process) = self.0.borrow_mut().process.take() {
            // SAFETY: closes our own handle once.
            let _ = unsafe { CloseHandle(HANDLE(process as *mut c_void)) };
        }
    }
}

/// `[loggedIn, sessionIndex, delegatedSessionId]`, only when signed in.
fn context(json: &str) -> Option<(u32, Option<String>)> {
    let (logged_in, index, page): (bool, String, String) = serde_json::from_str(json).ok()?;
    let index = if index.is_empty() { 0 } else { index.parse().ok().filter(|i| *i <= 99)? };
    let page_ok = page.len() <= 128
        && page.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    logged_in.then(|| (index, (!page.is_empty() && page_ok).then_some(page)))
}

/// The cookies the browser would send to music.youtube.com, and nothing else.
fn cookies(shared: &Shared, auth_user: u32, page_id: Option<String>) {
    let Some(core) = shared.borrow().core.clone() else { return };
    let target = Rc::clone(shared);
    let done = GetCookiesCompletedHandler::create(Box::new(move |result, list| {
        let header = result.ok().and_then(|()| header(&list?));
        let export = header.map(|cookie_header| Export {
            cookie_header,
            auth_user,
            page_id: page_id.clone(),
        });
        push(&target, ViewEvent::Exported(export));
        Ok(())
    }));
    // SAFETY: COM calls on the UI thread.
    let _ = unsafe {
        core.cast::<ICoreWebView2_2>().and_then(|core| {
            core.CookieManager()?.GetCookies(&HSTRING::from("https://music.youtube.com/"), &done)
        })
    };
}

/// A `Cookie:` header; `None` without the cookie that signs API requests.
fn header(list: &ICoreWebView2CookieList) -> Option<String> {
    let mut count = 0u32;
    // SAFETY: COM calls on the UI thread.
    unsafe { list.Count(&mut count) }.ok()?;
    let mut pairs = Vec::new();
    let mut signed = false;
    for index in 0..count {
        let cookie = unsafe { list.GetValueAtIndex(index) }.ok()?;
        let name = text(|out| unsafe { cookie.Name(out) });
        let value = text(|out| unsafe { cookie.Value(out) });
        signed |= name == "SAPISID" || name == "__Secure-3PAPISID";
        pairs.push(format!("{name}={value}"));
    }
    signed.then(|| pairs.join("; "))
}

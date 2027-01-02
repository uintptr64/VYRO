//! Compiles a script in a child process and loads the result here.
//!
//! QuickJS does not check bytecode: loading bytes it did not write itself can
//! corrupt memory. [`Bytecode`] can therefore only be made by
//! [`compile_in_child`], from the output of a child started from this very
//! executable. It lives in memory, never on disk, so it always matches the
//! engine that wrote it.
//!
//! Nothing is stripped: this engine keeps the source text with the debug
//! information, and a script that looks at itself through
//! `Function.prototype.toString` has to see what it would see loaded from source.

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};

use rquickjs::{Context, Ctx, Runtime, qjs};

/// First bytes of a compiler's answer; anything else is not loaded.
const MAGIC: &[u8] = b"ytm-qjsbc1\n";
/// Parsing a player recurses deeply; the main thread of a Windows process has
/// 1 MiB.
const STACK: usize = 16 * 1024 * 1024;
const MEMORY: usize = 768 * 1024 * 1024;

/// A compiled script, written by this executable's own engine.
pub struct Bytecode(Vec<u8>);

/// The compiler process's whole work: a script on `input`, its bytecode on
/// `output`.
pub fn serve_compiler(
    mut input: impl Read + Send,
    mut output: impl Write + Send,
) -> io::Result<()> {
    let mut source = String::new();
    input.read_to_string(&mut source)?;
    let code = std::thread::Builder::new()
        .stack_size(STACK * 2)
        .spawn(move || compile(source))?
        .join()
        .map_err(|_| io::Error::other("compiler failed"))?
        .map_err(io::Error::other)?;
    output.write_all(MAGIC)?;
    output.write_all(&(code.len() as u64).to_le_bytes())?;
    output.write_all(&code)?;
    output.flush()
}

fn compile(source: String) -> Result<Vec<u8>, String> {
    let runtime = Runtime::new().map_err(|err| err.to_string())?;
    runtime.set_memory_limit(MEMORY);
    runtime.set_max_stack_size(STACK);
    let context = Context::full(&runtime).map_err(|err| err.to_string())?;
    let length = source.len();
    // QuickJS wants a byte of zero after the source.
    let source = std::ffi::CString::new(source).map_err(|_| "a zero byte in the script")?;
    context.with(|ctx| {
        let raw = ctx.as_raw().as_ptr();
        // SAFETY: a live context; `source` is zero-terminated with `length`
        // bytes before it. COMPILE_ONLY runs nothing.
        let function = unsafe {
            qjs::JS_Eval(
                raw,
                source.as_ptr(),
                length as _,
                c"player".as_ptr(),
                qjs::JS_EVAL_FLAG_COMPILE_ONLY as i32,
            )
        };
        // SAFETY: reads only the value's tag.
        if unsafe { qjs::JS_IsException(function) } {
            let _ = ctx.catch();
            return Err("the script does not compile".to_owned());
        }
        let flags = qjs::JS_WRITE_OBJ_BYTECODE;
        let mut size = 0;
        // SAFETY: a value of this context; the buffer returned is ours to free.
        let buffer = unsafe { qjs::JS_WriteObject(raw, &mut size, function, flags as i32) };
        // SAFETY: the one reference to the compiled function.
        unsafe { qjs::JS_FreeValue(raw, function) };
        if buffer.is_null() {
            let _ = ctx.catch();
            return Err("the bytecode could not be written".to_owned());
        }
        // SAFETY: `size` bytes that JS_WriteObject just filled.
        let code = unsafe { std::slice::from_raw_parts(buffer, size as usize) }.to_vec();
        // SAFETY: freed once, after the copy.
        unsafe { qjs::js_free(raw, buffer.cast()) };
        Ok(code)
    })
}

/// Compiles the script made of `parts` in a process of its own: this executable started with
/// `argument`, which must make it call [`serve_compiler`] on its pipes. All the
/// memory parsing took ends with that process.
pub fn compile_in_child(argument: &str, parts: &[&str]) -> Result<Bytecode, String> {
    let exe = std::env::current_exe().map_err(|err| err.kind().to_string())?;
    let mut command = Command::new(exe);
    command.arg(argument).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Below normal priority, no console window.
        command.creation_flags(0x0000_4000 | 0x0800_0000);
    }
    let mut child = command.spawn().map_err(|err| err.kind().to_string())?;
    // One part after another: no joined copy of a whole player.
    let sent = child
        .stdin
        .take()
        .map(|mut input| parts.iter().try_for_each(|part| input.write_all(part.as_bytes())));
    let done = child.wait_with_output().map_err(|err| err.kind().to_string())?;
    if !done.status.success() || !matches!(sent, Some(Ok(()))) {
        return Err("the compiler process failed".to_owned());
    }
    unframe(done.stdout)
        .map(Bytecode)
        .ok_or_else(|| "the compiler's answer is incomplete".to_owned())
}

fn unframe(mut answer: Vec<u8>) -> Option<Vec<u8>> {
    let header = MAGIC.len() + 8;
    let size = answer.strip_prefix(MAGIC)?.get(..8)?.try_into().ok().map(u64::from_le_bytes)?;
    if (answer.len() - header) as u64 != size {
        return None;
    }
    answer.drain(..header);
    Some(answer)
}

/// Runs the compiled script and keeps its value in the global `name`.
pub fn define(ctx: &Ctx<'_>, name: &std::ffi::CStr, code: &Bytecode) -> rquickjs::Result<()> {
    let raw = ctx.as_raw().as_ptr();
    // SAFETY: a live context, and bytes this executable's engine wrote (the
    // only way to make a `Bytecode`), complete as their length said.
    let object = unsafe {
        qjs::JS_ReadObject(
            raw,
            code.0.as_ptr(),
            code.0.len() as _,
            qjs::JS_READ_OBJ_BYTECODE as i32,
        )
    };
    // SAFETY: reads only the value's tag.
    if unsafe { qjs::JS_IsException(object) } {
        return Err(rquickjs::Error::Exception);
    }
    // SAFETY: consumes the one reference to `object`.
    let value = unsafe { qjs::JS_EvalFunction(raw, object) };
    // SAFETY: reads only the value's tag.
    if unsafe { qjs::JS_IsException(value) } {
        return Err(rquickjs::Error::Exception);
    }
    // SAFETY: the global object is released below; setting the property
    // consumes the reference to `value`.
    unsafe {
        let global = qjs::JS_GetGlobalObject(raw);
        let set = qjs::JS_SetPropertyStr(raw, global, name.as_ptr(), value);
        qjs::JS_FreeValue(raw, global);
        if set < 0 {
            return Err(rquickjs::Error::Exception);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_answer_of_the_compiler_is_taken() {
        let mut answer = Vec::new();
        serve_compiler("(function(a){return a+1})".as_bytes(), &mut answer).unwrap();
        let code = Bytecode(unframe(answer.clone()).expect("framed"));
        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        context.with(|ctx| {
            define(&ctx, c"f", &code).unwrap();
            // The source is still there for a script that looks at itself.
            let text: String = ctx.eval("String(f) + f(1)").unwrap();
            assert_eq!(text, "function(a){return a+1}2");
        });
        assert!(unframe(b"running 3 tests\n".to_vec()).is_none());
        answer.pop();
        assert!(unframe(answer).is_none());
    }
}

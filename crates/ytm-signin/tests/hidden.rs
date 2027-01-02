//! The unseen renewal view and what keeps or removes the profile.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use ytm_signin::fake::Fake;
use ytm_signin::{Answer, Bounds, Export, Flow, HostEvent, Renewed, ViewEvent, profile};

const MUSIC: &str = "https://music.youtube.com/";

fn setup(name: &str) -> (std::path::PathBuf, Fake, Flow) {
    let dir = std::env::temp_dir().join(format!("ytm-hidden-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = Fake::default();
    let flow = Flow::new(Box::new(fake.clone()), Arc::new(|_, _| Answer::Stored), dir.clone());
    (dir, fake, flow)
}

fn renew(flow: &mut Flow) -> Receiver<Renewed> {
    let (done, answer) = channel();
    flow.renew_hidden(done);
    answer
}

#[test]
fn without_a_kept_profile_there_is_no_view() {
    let (dir, fake, mut flow) = setup("none");
    assert!(matches!(renew(&mut flow).try_recv(), Ok(Renewed::NoProfile)));
    assert!(fake.with(|s| s.profiles.is_empty()));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_unseen_view_exports_once_and_is_closed() {
    let (dir, fake, mut flow) = setup("ok");
    profile::persistent(&dir).unwrap();
    let answer = renew(&mut flow);
    // One at a time.
    assert!(matches!(renew(&mut flow).try_recv(), Ok(Renewed::Unavailable)));
    assert!(!flow.is_active() && flow.is_renewing());
    assert_eq!(fake.with(|s| (s.background, s.visible, s.profiles.len())), (1, false, 1));
    let now = Instant::now();
    fake.emit(ViewEvent::Loaded(MUSIC.into()));
    flow.tick(now);
    assert_eq!(fake.with(|s| s.export_requests), 1);
    fake.emit(ViewEvent::Exported(Some(Export {
        cookie_header: "SAPISID=synthetic".into(),
        auth_user: 0,
        page_id: None,
    })));
    flow.tick(now);
    assert!(matches!(answer.try_recv(), Ok(Renewed::Cookies(_))));
    assert_eq!(fake.with(|s| s.closed), 1);
    flow.tick(now);
    assert!(!flow.is_renewing());
    assert!(profile::exists(&dir));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_sign_in_page_a_signed_out_page_and_slowness() {
    for case in ["sign-in", "signed-out", "slow"] {
        let (dir, fake, mut flow) = setup(case);
        profile::persistent(&dir).unwrap();
        let answer = renew(&mut flow);
        let mut now = Instant::now();
        flow.tick(now);
        match case {
            "sign-in" => fake.emit(ViewEvent::Loaded("https://accounts.google.com/x".into())),
            "signed-out" => fake.emit(ViewEvent::Loaded(MUSIC.into())),
            _ => {}
        }
        for _ in 0..100 {
            flow.tick(now);
            now += Duration::from_secs(1);
        }
        let answer = answer.try_recv().expect(case);
        if case == "slow" {
            assert!(matches!(answer, Renewed::Unavailable));
        } else {
            assert!(matches!(answer, Renewed::NeedsUser), "{case}");
        }
        assert!(!flow.is_renewing(), "{case}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn quitting_is_quick_and_never_removes_the_profile() {
    for first_sign_in in [false, true] {
        let (dir, fake, mut flow) = setup(if first_sign_in { "quit-in" } else { "quit" });
        fake.with(|s| s.lingering = true);
        if first_sign_in {
            flow.start(Bounds::default());
        } else {
            profile::persistent(&dir).unwrap();
            drop(renew(&mut flow));
        }
        let started = Instant::now();
        flow.host_event(HostEvent::Close);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(fake.with(|s| s.closed > 0));
        assert!(profile::exists(&dir), "{first_sign_in}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn giving_up_a_first_sign_in_removes_its_profile_but_a_kept_one_stays() {
    for kept in [false, true] {
        let (dir, _fake, mut flow) = setup(if kept { "cancel-kept" } else { "cancel" });
        if kept {
            profile::persistent(&dir).unwrap();
        }
        flow.start(Bounds::default());
        flow.cancel();
        flow.tick(Instant::now());
        assert_eq!(profile::exists(&dir), kept);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn an_unfinished_sign_out_deletion_finishes_before_the_profile_is_used_again() {
    let (dir, _fake, mut flow) = setup("removal");
    let path = profile::persistent(&dir).unwrap();
    std::fs::write(path.join("cookies"), "x").unwrap();
    // As left by a sign-out whose files were locked.
    std::fs::write(dir.join("signin-profile-remove"), "").unwrap();
    assert!(!profile::exists(&dir));
    assert!(matches!(renew(&mut flow).try_recv(), Ok(Renewed::NoProfile)));
    profile::finish_removal(&dir).unwrap();
    assert!(!path.exists() && !dir.join("signin-profile-remove").exists());
    let _ = std::fs::remove_dir_all(dir);
}

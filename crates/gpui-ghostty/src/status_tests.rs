use super::*;

fn field(value: &str) -> NativeText {
    NativeText {
        ptr: value.as_ptr(),
        len: value.len(),
    }
}

fn report(wakeup: &NativeWakeup, id: &str, state: &str, app: &str) {
    let report = NativeReport {
        state: field(state),
        id: field(id),
        app: field(app),
        kind: field(if state == "blocked" { "auth" } else { "" }),
        message: field("OK?"),
        title: field("Task"),
        progress: if state == "blocked" { 45 } else { 255 },
    };
    // SAFETY: All inputs live until the callback returns.
    unsafe { native_program_status(wakeup.userdata(), &report, std::ptr::null(), 0) };
}

#[test]
fn coalesced_reports_are_complete_and_scoped_to_the_originating_surface() {
    let wakeup = NativeWakeup::new();
    let other = NativeWakeup::new();
    report(&wakeup, "", "idle", "root");
    report(&wakeup, "build/test", "working", "");
    report(&wakeup, "build/test", "blocked", "");
    assert_eq!(wakeup.receiver.try_recv(), Ok(()));
    assert!(wakeup.receiver.is_empty());
    let first = wakeup.take_program_status(true).expect("snapshot");
    assert_eq!(first.records().len(), 2);
    assert_eq!(first.get("").expect("root").state, ProgramState::Idle);
    let task = first.get("build/test").expect("task");
    assert_eq!(task.state, ProgramState::Blocked);
    assert_eq!(task.title, "Task");
    assert_eq!(task.message, "OK?");
    assert_eq!(task.progress, Some(45));
    assert_eq!(task.kind.as_deref(), Some("auth"));
    assert_eq!(first.app("build/test"), Some("root"));
    assert!(wakeup.take_program_status(true).is_none());
    assert!(other.receiver.is_empty());
    assert!(other.take_program_status(true).is_none());

    report(&wakeup, "build", "working", "cargo");
    report(&wakeup, "build/test", "done", "");
    let second = wakeup.take_program_status(true).expect("updated");
    let task = second.get("build/test").expect("task");
    assert_eq!(task.progress, None);
    assert_eq!(task.kind, None);
    assert_eq!(second.app("build/test"), Some("cargo"));
    assert_eq!(first.app("build/test"), Some("root"));
    report(&wakeup, "build", "done", "");
    let latest = wakeup.take_program_status(true).expect("updated");
    assert_eq!(latest.app("build/test"), Some("root"));
}

#[test]
fn clear_removes_only_the_named_subtree_even_without_a_parent() {
    let wakeup = NativeWakeup::new();
    for id in ["", "a/b/c", "a/bc", "a/bc/d", "ab"] {
        report(&wakeup, id, "done", "");
    }
    report(&wakeup, "a/b", "clear", "");
    report(&wakeup, "a/bc", "clear", "");
    let remaining = wakeup.take_program_status(true).expect("remaining");
    assert_eq!(
        remaining
            .records()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        ["", "ab"]
    );
    report(&wakeup, "", "clear", "");
    assert_eq!(
        wakeup.take_program_status(true),
        Some(ProgramStatus::default())
    );
}

#[test]
fn prompt_and_exit_clear_pending_or_delivered_transients_once() {
    for prompt in [true, false] {
        for delivered in [true, false] {
            let wakeup = NativeWakeup::new();
            for (id, state) in [
                ("", "working"),
                ("a", "blocked"),
                ("a/b", "done"),
                ("c", "idle"),
                ("d", "error"),
            ] {
                report(&wakeup, id, state, "");
            }
            if delivered {
                assert_eq!(wakeup.receiver.try_recv(), Ok(()));
                assert_eq!(
                    wakeup
                        .take_program_status(true)
                        .expect("snapshot")
                        .records()
                        .len(),
                    5
                );
            }
            if prompt {
                report(&wakeup, "", "prompt", "");
                assert_eq!(wakeup.receiver.try_recv(), Ok(()));
            }
            let remaining = wakeup.take_program_status(prompt).expect("remaining");
            assert_eq!(
                remaining
                    .records()
                    .map(|record| record.id.as_str())
                    .collect::<Vec<_>>(),
                ["a/b", "c", "d"]
            );
            report(&wakeup, "", "prompt", "");
            assert!(wakeup.take_program_status(false).is_none());
        }
    }
}

#[test]
fn report_after_prompt_replaces_pending_clear() {
    let wakeup = NativeWakeup::new();
    report(&wakeup, "", "blocked", "");
    report(&wakeup, "", "prompt", "");
    report(&wakeup, "", "working", "");
    let current = wakeup.take_program_status(true).expect("snapshot");
    assert_eq!(current.get("").expect("root").state, ProgramState::Working);
}

#[test]
fn at_capacity_the_least_recently_updated_record_alone_is_evicted() {
    let wakeup = NativeWakeup::new();
    for i in 0..256 {
        report(&wakeup, &i.to_string(), "working", "");
    }
    report(&wakeup, "0", "done", "");
    report(&wakeup, "1/test", "working", "");
    let full = wakeup.take_program_status(true).expect("snapshot");
    assert_eq!(full.records().len(), 256);
    assert_eq!(full.get("0").expect("recent").state, ProgramState::Done);
    assert!(full.get("1").is_none());
    assert!(full.get("1/test").is_some());
}

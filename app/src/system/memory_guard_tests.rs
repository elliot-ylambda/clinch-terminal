use std::collections::HashMap;

use super::*;

#[test]
fn descendants_walks_the_whole_tree_below_root_only() {
    // 1 launchd → 100 Clinch → 101 terminal server → 102 shell → 103 claude → 104 python
    // 200 is Chrome, a sibling of Clinch, and must never be included.
    let table = [
        (1, 0),
        (100, 1),
        (101, 100),
        (102, 101),
        (103, 102),
        (104, 103),
        (200, 1),
        (201, 200),
    ];
    let mut found = descendants(100, &table);
    found.sort();
    assert_eq!(found, vec![101, 102, 103, 104]);
}

#[test]
fn descendants_survives_a_cycle_and_self_parent() {
    let table = [(5, 5), (6, 7), (7, 6), (8, 5)];
    assert_eq!(descendants(5, &table), vec![8]);
}

#[test]
fn limit_of_zero_turns_the_guard_off() {
    assert_eq!(limit_bytes(0), None);
    assert_eq!(limit_bytes(8), Some(8 * 1024 * 1024 * 1024));
}

#[test]
fn claude_versioned_binary_counts_as_an_agent() {
    assert!(is_agent_name("claude"));
    assert!(is_agent_name("codex"));
    assert!(is_agent_name("2.1.330"));
    assert!(!is_agent_name("python3"));
    assert!(!is_agent_name("node"));
    assert!(!is_agent_name("12345"));
}

#[test]
fn agent_ancestor_names_the_nearest_session_below_clinch() {
    let parents: HashMap<i32, i32> =
        [(101, 100), (102, 101), (103, 102), (104, 103), (105, 104)].into();
    let names: HashMap<i32, String> = [
        (101, "stable"),
        (102, "zsh"),
        (103, "2.1.330"),
        (104, "zsh"),
        (105, "Python"),
    ]
    .into_iter()
    .map(|(pid, name)| (pid, name.to_string()))
    .collect();
    assert_eq!(
        agent_ancestor(105, 100, &parents, &names).as_deref(),
        Some("2.1.330")
    );
    assert_eq!(agent_ancestor(102, 100, &parents, &names), None);
}

#[test]
fn describe_names_the_process_size_session_and_worktree() {
    let message = describe(&StoppedProcess {
        pid: 50959,
        name: "Python".into(),
        footprint_bytes: 9 * 1024 * 1024 * 1024,
        cwd: Some("/tmp/r47b".into()),
        agent: Some("claude".into()),
    });
    assert_eq!(
        message,
        "Stopped Python (pid 50959) at 9.0 GB, over the memory limit, started by claude, in /tmp/r47b"
    );
}

fn stopped(pid: i32, name: &str, cwd: Option<&str>) -> StoppedProcess {
    StoppedProcess {
        pid,
        name: name.into(),
        footprint_bytes: 9 * 1024 * 1024 * 1024,
        cwd: cwd.map(Into::into),
        agent: Some("codex".into()),
    }
}

#[test]
fn notice_is_short_and_names_only_the_folder() {
    assert_eq!(
        notice(&stopped(1, "osascript", Some("/work/trees/night-deploy"))),
        "Stopped osascript in night-deploy: it was using 9.0 GB of memory"
    );
    for cwd in [None, Some("/")] {
        assert_eq!(
            notice(&stopped(1, "osascript", cwd)),
            "Stopped osascript: it was using 9.0 GB of memory"
        );
    }
}

#[test]
fn a_repeat_of_the_same_program_in_the_same_folder_is_noticed_once() {
    let mut guard = MemoryGuard::default();
    let first = stopped(1, "osascript", Some("/a"));
    assert!(!guard.already_noticed(&first));
    guard.noticed.insert(notice_key(&first));

    assert!(guard.already_noticed(&stopped(2, "osascript", Some("/a"))));
    assert!(!guard.already_noticed(&stopped(3, "git", Some("/a"))));
    assert!(!guard.already_noticed(&stopped(4, "osascript", Some("/b"))));
}

#[cfg(target_os = "macos")]
#[test]
fn stops_a_real_child_that_passes_the_limit_and_spares_one_below_it() {
    use command::blocking::Command;
    // A child that touches 64 MB and then sleeps, and a sleeper that holds almost nothing.
    let mut big = Command::new("/usr/bin/python3")
        .args([
            "-c",
            "import time; b = bytearray(64 * 1024 * 1024); time.sleep(30)",
        ])
        .spawn()
        .expect("python3 is part of macOS");
    let mut small = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));

    let stopped = platform::stop_descendants_over(std::process::id() as i32, 32 * 1024 * 1024);

    let pids: Vec<i32> = stopped.iter().map(|p| p.pid).collect();
    assert!(
        pids.contains(&(big.id() as i32)),
        "expected {} in {pids:?}",
        big.id()
    );
    assert!(!pids.contains(&(small.id() as i32)));
    assert!(
        big.wait().unwrap().code().is_none(),
        "the big child should die by signal"
    );
    small.kill().unwrap();
    let _ = small.wait();
}

//! `ruddr run` as the CLI calls it: flag parsing, the default state
//! directory, registry registration, and the rules for a custom app-server
//! command. These tests set RUDDR_REGISTRY_DIR, so they live in their own
//! test binary and run one at a time.

use ruddr_core::Exit;
use ruddr_core::state::{self, Status};
use ruddr_runner::run_command;
use std::path::PathBuf;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

/// Finds the example in the profile directory above this test executable.
/// Cargo's build-dir layout v2 (default since Cargo 1.100) runs tests from
/// `<profile>/build/<pkg>/<hash>/out/` instead of `<profile>/deps/`; examples
/// stay in `<profile>/examples/` under both layouts.
fn fake_app_server() -> String {
    let file = format!("fake_app_server{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe().unwrap();
    let path = exe
        .ancestors()
        .map(|dir| dir.join("examples").join(&file))
        .find(|path| path.exists())
        .unwrap_or_else(|| {
            panic!(
                "missing examples/{file} above {}; build it with `mbx test -p ruddr-runner`",
                exe.display()
            )
        });
    path.to_string_lossy().into_owned()
}

struct Workspace {
    root: PathBuf,
    registry: PathBuf,
}

impl Workspace {
    fn new() -> Workspace {
        let base = if cfg!(unix) { PathBuf::from("/tmp") } else { std::env::temp_dir() };
        let root = base.join(format!("ruddr-cmd-{}", ruddr_core::fsutil::random_hex(4)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("prompt.md"), "task").unwrap();
        let registry = root.join("registry");
        // SAFETY: SERIAL keeps the tests in this binary from racing on the environment.
        unsafe {
            std::env::set_var("RUDDR_REGISTRY_DIR", &registry);
            // Defaults come from the built-in catalog, not the user's models.json.
            std::env::set_var("RUDDR_MODELS_FILE", root.join("models.json"));
        }
        Workspace { root, registry }
    }

    fn arg(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("RUDDR_REGISTRY_DIR");
            std::env::remove_var("RUDDR_MODELS_FILE");
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|a| a.to_string()).collect()
}

#[test]
fn a_run_without_state_dir_uses_an_ignored_default_and_registers() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let ws = Workspace::new();
    let fake = fake_app_server();
    let prompt = ws.arg("prompt.md");
    let cwd = ws.root.to_string_lossy().into_owned();
    run_command(args(&[
        "--prompt-file",
        &prompt,
        "--cwd",
        &cwd,
        "--sandbox",
        "read-only",
        "--",
        &fake,
        "--complete-on-start",
    ]))
    .unwrap();

    let base = ws.root.join(".scratch").join("ruddr");
    assert_eq!(std::fs::read_to_string(base.join(".gitignore")).unwrap(), "*\n");
    let runs: Vec<PathBuf> = std::fs::read_dir(&base)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(runs.len(), 1, "{runs:?}");
    let run = state::read_state(&runs[0]).unwrap();
    assert_eq!(run.status, Status::Completed);
    assert_eq!(run.model, "gpt-6-astra", "Codex runs use the catalog default");
    let registered = ruddr_core::registry::registered_in(std::slice::from_ref(&ws.registry));
    assert_eq!(registered.len(), 1);
    assert_eq!(
        std::fs::canonicalize(&registered[0]).unwrap(),
        std::fs::canonicalize(&runs[0]).unwrap()
    );
}

#[test]
fn a_custom_command_needs_the_separator() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let ws = Workspace::new();
    let fake = fake_app_server();
    let prompt = ws.arg("prompt.md");
    let bare = run_command(args(&["--prompt-file", &prompt, "--state-dir", &ws.arg("bare"), &fake])).unwrap_err();
    assert!(bare.message.contains("after --"), "{bare}");
    let empty = run_command(args(&["--prompt-file", &prompt, "--state-dir", &ws.arg("empty"), "--"])).unwrap_err();
    assert!(empty.message.contains("after -- is empty"), "{empty}");
    run_command(args(&[
        "--prompt-file",
        &prompt,
        "--state-dir",
        &ws.arg("explicit"),
        "--model",
        "m",
        "--",
        &fake,
        "--complete-on-start",
    ]))
    .unwrap();
    assert_eq!(state::read_state(&ws.root.join("explicit")).unwrap().status, Status::Completed);
}

#[test]
fn usage_errors_exit_two() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let ws = Workspace::new();
    let missing = run_command(args(&["--state-dir", &ws.arg("run")])).unwrap_err();
    assert_eq!((missing.exit, missing.message.as_str()), (Exit::Usage, "--prompt-file is required"));
    assert_eq!(run_command(args(&["--bogus"])).unwrap_err().exit, Exit::Usage);
    assert_eq!(run_command(args(&["-prompt-file", "x"])).unwrap_err().exit, Exit::Usage);
    let provider = run_command(args(&["--prompt-file", "x", "--provider", "other"])).unwrap_err();
    assert_eq!(provider.exit, Exit::Usage);
    let config = run_command(args(&["--prompt-file", "x", "--config", "a=b", "--", "broker"])).unwrap_err();
    assert_eq!(config.exit, Exit::Usage);
    run_command(args(&["--help"])).unwrap();
    assert!(!ws.root.join("run").exists(), "a usage error created the state directory");
}

#[test]
fn a_repeated_request_id_reports_the_first_run_instead_of_starting_another() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let ws = Workspace::new();
    let fake = fake_app_server();
    let prompt = ws.arg("prompt.md");
    let cwd = ws.root.to_string_lossy().into_owned();
    let started = ws.root.join("started");
    let launch = |key: &str| {
        run_command(args(&[
            "--prompt-file",
            &prompt,
            "--cwd",
            &cwd,
            "--request-id",
            key,
            "--model",
            "m",
            "--",
            &fake,
            "--complete-on-start",
            "--sandbox-env-log",
            &started.to_string_lossy(),
        ]))
    };
    launch("task-7").unwrap();
    let dir = ws.root.join(".scratch").join("ruddr").join("req-task-7");
    let first = state::read_state(&dir).unwrap();
    assert_eq!((first.status, first.request_id.as_deref()), (Status::Completed, Some("task-7")));
    std::fs::remove_file(&started).unwrap();

    // The retry starts no provider and leaves the first run untouched.
    launch("task-7").unwrap();
    assert!(!started.exists(), "the retry started a second provider");
    assert_eq!(state::read_state(&dir).unwrap(), first);
    assert_eq!(ruddr_core::registry::registered_in(std::slice::from_ref(&ws.registry)).len(), 1);

    // An explicit state directory must hold a run with the same key.
    let explicit = run_command(args(&[
        "--prompt-file",
        &prompt,
        "--state-dir",
        &dir.to_string_lossy(),
        "--request-id",
        "other",
        "--",
        &fake,
    ]))
    .unwrap_err();
    assert!(explicit.message.contains("different request ID"), "{explicit}");

    let bad = run_command(args(&["--prompt-file", &prompt, "--request-id", "../x"])).unwrap_err();
    assert_eq!(bad.exit, Exit::Usage);
}

#[test]
fn a_nested_run_stays_inside_the_parent_sandbox() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let ws = Workspace::new();
    let fake = fake_app_server();
    let prompt = ws.arg("prompt.md");
    let exported = ws.root.join("exported");
    let launch = |name: &str, sandbox: Option<&str>| {
        let state_dir = ws.arg(name);
        let mut list = vec!["--prompt-file", &prompt, "--state-dir", &state_dir, "--model", "m"];
        if let Some(sandbox) = sandbox {
            list.extend(["--sandbox", sandbox]);
        }
        let log = exported.to_string_lossy().into_owned();
        list.extend(["--", &fake, "--complete-on-start", "--sandbox-env-log", &log]);
        run_command(args(&list))
    };

    // A top-level run exports its sandbox to the provider.
    launch("top", Some("danger-full-access")).unwrap();
    assert_eq!(std::fs::read_to_string(&exported).unwrap(), "danger-full-access");

    // SAFETY: SERIAL keeps the tests in this binary from racing on the environment.
    unsafe { std::env::set_var("RUDDR_SANDBOX", "read-only") };
    let defaulted = launch("defaulted", None);
    let widened = launch("widened", Some("workspace-write"));
    unsafe { std::env::remove_var("RUDDR_SANDBOX") };

    defaulted.unwrap();
    assert_eq!(state::read_state(&ws.root.join("defaulted")).unwrap().sandbox, "read-only");
    assert_eq!(std::fs::read_to_string(&exported).unwrap(), "read-only");
    let error = widened.unwrap_err();
    assert!(error.message.contains("cannot widen"), "{error}");
    assert!(!ws.root.join("widened").exists(), "a refused run created its state directory");
}

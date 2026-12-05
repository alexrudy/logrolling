use std::io::{BufRead, BufReader, Read};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use logrolling::Guard;
use tempfile::TempDir;
use tracing::{Dispatch, dispatcher};
use tracing_subscriber::prelude::*;

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::Builder::new()
                .prefix("lr")
                .tempdir_in("/tmp")
                .unwrap(),
        }
    }

    fn socket(&self, stem: &str) -> PathBuf {
        self.dir.path().join(format!("{stem}.sock"))
    }

    fn service(&self, name: &str, pid: u32) -> (Dispatch, Guard) {
        let (layer, guard) = logrolling::builder(name)
            .socket_path(self.socket(&format!("{name}-{pid}")))
            .build()
            .unwrap();
        (
            Dispatch::new(tracing_subscriber::registry().with(layer)),
            guard,
        )
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_logrolling"));
        command
            .args(args)
            .env("LOGROLLING_DIR", self.dir.path())
            .env_remove("RUST_LOG");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

fn log(dispatch: &Dispatch, message: &str) {
    dispatcher::with_default(dispatch, || tracing::info!("{message}"));
}

#[test]
fn lists_live_services_and_removes_stale_sockets() {
    let fixture = Fixture::new();
    let empty = fixture.run(&["list"]);
    assert!(empty.status.success());
    assert!(text(&empty.stderr).contains("no services"));

    let _service = fixture.service("my-app", 11);
    drop(UnixListener::bind(fixture.socket("dead-12")).unwrap());

    let output = fixture.run(&["list"]);
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    assert!(stdout.contains("my-app") && stdout.contains("11"));
    assert!(!stdout.contains("dead"));
    assert!(!fixture.socket("dead-12").exists());
}

#[test]
fn attaches_to_the_only_service_or_by_name() {
    let fixture = Fixture::new();
    let (first, _first) = fixture.service("first", 1);
    log(&first, "from the first");

    for args in [
        &["attach", "--no-follow"][..],
        &["attach", "first", "--no-follow"],
    ] {
        let output = fixture.run(args);
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert!(text(&output.stdout).contains("from the first"));
        assert!(
            !text(&output.stdout).contains('\x1b'),
            "color off in a pipe"
        );
        assert!(text(&output.stderr).contains("attached to first"));
    }

    let (second, _second) = fixture.service("second", 2);
    log(&second, "from the second");
    let ambiguous = fixture.run(&["attach", "--no-follow"]);
    assert!(!ambiguous.status.success());
    assert!(text(&ambiguous.stderr).contains("first-1, second-2"));

    let socket = fixture.socket("second-2");
    let output = fixture.run(&[
        "attach",
        "--socket",
        socket.to_str().unwrap(),
        "--no-follow",
        "--format",
        "json",
    ]);
    assert!(text(&output.stdout).contains(r#""message":"from the second""#));
}

#[test]
fn options_reach_the_service() {
    let fixture = Fixture::new();
    let (dispatch, _guard) = fixture.service("app", 1);
    log(&dispatch, "old");

    let none = fixture.run(&["attach", "--no-follow", "--replay", "0s"]);
    assert!(none.status.success());
    assert_eq!(text(&none.stdout), "");

    let spans = fixture.run(&["attach", "--no-follow", "--span-events", "close"]);
    assert!(text(&spans.stderr).contains("captures none"));

    let color = fixture.run(&["attach", "--no-follow", "--color", "always"]);
    assert!(text(&color.stdout).contains('\x1b'));
}

#[test]
fn filters_by_argument_or_rust_log() {
    let fixture = Fixture::new();
    let (dispatch, _guard) = fixture.service("app", 1);
    dispatcher::with_default(&dispatch, || {
        tracing::debug!("detail");
        tracing::warn!("problem");
    });
    let attach = |args: &[&str], rust_log: Option<&str>| {
        let mut command = fixture.command(&["attach", "--no-follow"]);
        command.args(args);
        if let Some(value) = rust_log {
            command.env("RUST_LOG", value);
        }
        command.output().unwrap()
    };
    let shows = |output: &Output| {
        let stdout = text(&output.stdout);
        (stdout.contains("detail"), stdout.contains("problem"))
    };

    assert_eq!(shows(&attach(&[], None)), (true, true));
    assert_eq!(shows(&attach(&["-f", "warn"], None)), (false, true));

    let env = attach(&[], Some("warn"));
    assert_eq!(shows(&env), (false, true));
    assert!(text(&env.stderr).contains("RUST_LOG=warn"));
    assert_eq!(shows(&attach(&["-f", "debug"], Some("off"))), (true, true));

    let more = attach(&["--filter", "trace"], None);
    assert!(text(&more.stderr).contains("only captures"));
    assert!(!text(&attach(&["-f", "debug"], None).stderr).contains("only captures"));

    let bad = attach(&["-f", "app=loud"], None);
    assert!(!bad.status.success());
    assert!(text(&bad.stderr).contains("unknown level"));
}

#[test]
fn follows_until_the_service_stops() {
    let fixture = Fixture::new();
    let (dispatch, guard) = fixture.service("app", 1);
    log(&dispatch, "replayed");

    let mut child = fixture
        .command(&["attach"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.next().unwrap().unwrap().ends_with("replayed"));
    log(&dispatch, "live");
    assert!(lines.next().unwrap().unwrap().ends_with("live"));

    drop(guard);
    assert!(lines.next().is_none());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(stderr.contains("service disconnected"));
    assert!(child.wait().unwrap().success());
}

#[test]
fn closed_pipe_exits_quietly() {
    let fixture = Fixture::new();
    let (dispatch, _guard) = fixture.service("app", 1);
    let mut child = fixture
        .command(&["attach"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    log(&dispatch, "nobody is reading");
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(!text(&output.stderr).contains("panic"));
}

#[test]
fn tui_refuses_to_run_without_a_terminal() {
    let output = Fixture::new().run(&["tui"]);
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("needs a terminal"));
}

#[test]
fn unknown_service_is_an_error() {
    let output = Fixture::new().run(&["attach", "nope"]);
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("no service named"));
}

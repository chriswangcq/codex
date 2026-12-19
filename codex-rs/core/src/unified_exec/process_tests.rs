#![cfg(test)]

use super::process::MonitorOutputChunk;
use super::process::OutputBuffers;
use super::process::OutputDrainPolicy;
use super::process::OutputHandles;
use super::process::UnifiedExecProcess;
use super::process::monitor_capture_channel;
use crate::unified_exec::UnifiedExecError;
use codex_exec_server::ExecOutputStream;
use codex_exec_server::ExecProcess;
use codex_exec_server::ExecProcessEventReceiver;
use codex_exec_server::ExecProcessFuture;
use codex_exec_server::ExecServerError;
use codex_exec_server::ProcessId;
use codex_exec_server::ProcessSignal;
use codex_exec_server::ReadResponse;
use codex_exec_server::StartedExecProcess;
use codex_exec_server::WriteResponse;
use codex_exec_server::WriteStatus;
use pretty_assertions::assert_eq;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Cleanup {
    Terminate,
    AbandonStart,
}

struct MockExecProcess {
    process_id: ProcessId,
    write_response: WriteResponse,
    read_responses: Mutex<VecDeque<ReadResponse>>,
    terminate_error: Option<String>,
    terminate_never: bool,
    wake_tx: watch::Sender<u64>,
    cleanup: mpsc::UnboundedSender<Cleanup>,
}

impl MockExecProcess {
    async fn read(&self) -> Result<ReadResponse, ExecServerError> {
        Ok(self
            .read_responses
            .lock()
            .await
            .pop_front()
            .unwrap_or(ReadResponse {
                chunks: Vec::new(),
                next_seq: 1,
                exited: false,
                exit_code: None,
                closed: false,
                failure: None,
                sandbox_denied: false,
            }))
    }

    async fn terminate(&self) -> Result<(), ExecServerError> {
        if self.terminate_never {
            std::future::pending::<()>().await;
        }
        let _ = self.cleanup.send(Cleanup::Terminate);
        if let Some(message) = &self.terminate_error {
            return Err(ExecServerError::Protocol(message.clone()));
        }
        Ok(())
    }
}

impl ExecProcess for MockExecProcess {
    fn process_id(&self) -> &ProcessId {
        &self.process_id
    }

    fn subscribe_wake(&self) -> watch::Receiver<u64> {
        self.wake_tx.subscribe()
    }

    fn subscribe_events(&self) -> ExecProcessEventReceiver {
        ExecProcessEventReceiver::empty()
    }

    fn read(
        &self,
        _after_seq: Option<u64>,
        _max_bytes: Option<usize>,
        _wait_ms: Option<u64>,
    ) -> ExecProcessFuture<'_, ReadResponse> {
        Box::pin(MockExecProcess::read(self))
    }

    fn write(&self, _chunk: Vec<u8>) -> ExecProcessFuture<'_, WriteResponse> {
        Box::pin(async { Ok(self.write_response.clone()) })
    }

    fn signal(&self, _signal: ProcessSignal) -> ExecProcessFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn terminate(&self) -> ExecProcessFuture<'_, ()> {
        Box::pin(MockExecProcess::terminate(self))
    }

    fn force_terminate(&self) -> ExecProcessFuture<'_, ()> {
        ExecProcess::terminate(self)
    }

    fn abandon_start(self: Arc<Self>) {
        let _ = self.cleanup.send(Cleanup::AbandonStart);
    }
}

fn remote_start(
    write_status: WriteStatus,
    terminate_error: Option<String>,
    sandbox_type: impl Into<Option<codex_sandboxing::SandboxType>>,
) -> (StartedExecProcess, mpsc::UnboundedReceiver<Cleanup>) {
    let (wake_tx, _wake_rx) = watch::channel(0);
    let (cleanup, observed) = mpsc::unbounded_channel();
    let started = StartedExecProcess {
        process: Arc::new(MockExecProcess {
            process_id: "test-process".to_string().into(),
            write_response: WriteResponse {
                status: write_status,
            },
            read_responses: Mutex::new(VecDeque::new()),
            terminate_error,
            terminate_never: false,
            wake_tx,
            cleanup,
        }),
        sandbox_type: sandbox_type.into(),
    };

    (started, observed)
}

pub(super) async fn remote_process(
    write_status: WriteStatus,
    terminate_error: Option<String>,
    sandbox_type: impl Into<Option<codex_sandboxing::SandboxType>>,
) -> UnifiedExecProcess {
    remote_process_with_cleanup(write_status, terminate_error, sandbox_type)
        .await
        .0
}

pub(super) async fn remote_process_with_cleanup(
    write_status: WriteStatus,
    terminate_error: Option<String>,
    sandbox_type: impl Into<Option<codex_sandboxing::SandboxType>>,
) -> (UnifiedExecProcess, mpsc::UnboundedReceiver<Cleanup>) {
    let (started, observed) = remote_start(write_status, terminate_error, sandbox_type);
    let process = UnifiedExecProcess::from_exec_server_started(
        started,
        OutputDrainPolicy::WaitForOutputClosure,
        /*capture_monitor_output*/ false,
    )
    .check_for_early_sandbox_denial()
    .await
    .expect("remote process should start");
    (process, observed)
}

#[tokio::test]
async fn dropping_remote_start_during_exit_grace_abandons_it_once() {
    let (started, mut observed) = remote_start(
        WriteStatus::Accepted,
        /*terminate_error*/ None,
        /*sandbox_type*/ None,
    );
    let process = UnifiedExecProcess::from_exec_server_started(
        started,
        OutputDrainPolicy::WaitForOutputClosure,
        /*capture_monitor_output*/ false,
    );
    let mut starting = Box::pin(process.check_for_early_sandbox_denial());
    assert!(futures::poll!(&mut starting).is_pending());
    drop(starting);

    assert_eq!(observed.recv().await, Some(Cleanup::AbandonStart));
    assert_eq!(observed.recv().await, None);
}

#[tokio::test(start_paused = true)]
async fn dropping_explicitly_abandoned_remote_start_does_not_clean_up_twice() {
    let (process, mut observed) = remote_process_with_cleanup(
        WriteStatus::Accepted,
        /*terminate_error*/ None,
        /*sandbox_type*/ None,
    )
    .await;
    process.abandon_start();
    assert_eq!(observed.try_recv(), Ok(Cleanup::AbandonStart));

    drop(process);
    assert_eq!(observed.recv().await, None);

pub(crate) async fn completed_monitor_process_for_test()
-> (Arc<UnifiedExecProcess>, OutputHandles, Arc<AtomicUsize>) {
    let termination_attempts = Arc::new(AtomicUsize::new(0));
    let terminator_attempts = Arc::clone(&termination_attempts);
    let (writer_tx, _writer_rx) = mpsc::channel(1);
    let (stdout_tx, stdout_rx) = broadcast::channel(1);
    drop(stdout_tx);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    exit_tx
        .send(0)
        .expect("driver exit receiver should be open");
    let spawned = codex_utils_pty::spawn_from_driver(codex_utils_pty::ProcessDriver {
        writer_tx,
        stdout_rx,
        stderr_rx: None,
        exit_rx,
        terminator: Some(Box::new(move |_mode| {
            terminator_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })),
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });
    let process = Arc::new(
        UnifiedExecProcess::from_spawned(spawned,
            codex_sandboxing::SandboxType::None,
            /*capture_monitor_output*/ true,),
    );
    let output = process.output_handles().clone();
    (process, output, termination_attempts)
}

pub(crate) async fn blocking_terminate_remote_process(
    capture_monitor_output: bool,
) -> UnifiedExecProcess {
    let (wake_tx, _wake_rx) = watch::channel(0);
    let started = StartedExecProcess {
        process: Arc::new(MockExecProcess {
            process_id: "blocking-terminate".to_string().into(),
            write_response: WriteResponse {
                status: WriteStatus::Accepted,
            },
            read_responses: Mutex::new(VecDeque::new()),
            terminate_error: None,
            terminate_never: true,
            wake_tx,
            cleanup: mpsc::unbounded_channel().0,
        }),
        sandbox_type: Some(codex_sandboxing::SandboxType::None),
    };

    UnifiedExecProcess::from_exec_server_started(
        started,
        OutputDrainPolicy::WaitForOutputClosure,
        capture_monitor_output,
    )
    .check_for_early_sandbox_denial()
    .await
    .expect("remote process should start")
}

#[tokio::test(start_paused = true)]
async fn remote_final_drain_preserves_monitor_capture_until_output_closes() {
    for capture_monitor_output in [false, true] {
        let (wake_tx, _wake_rx) = watch::channel(0);
        let started = StartedExecProcess {
            process: Arc::new(MockExecProcess {
                process_id: "exited-with-open-output".to_string().into(),
                write_response: WriteResponse {
                    status: WriteStatus::StdinClosed,
                },
                read_responses: Mutex::new(VecDeque::from([ReadResponse {
                    chunks: Vec::new(),
                    next_seq: 1,
                    exited: true,
                    exit_code: Some(0),
                    closed: false,
                    failure: None,
                    sandbox_denied: false,
                }])),
                terminate_error: None,
                terminate_never: false,
                wake_tx,
                cleanup: mpsc::unbounded_channel().0,
            }),
            sandbox_type: Some(codex_sandboxing::SandboxType::None),
        };
        let process = UnifiedExecProcess::from_exec_server_started(
            started,
            OutputDrainPolicy::WaitForOutputClosure,
            capture_monitor_output,
        )
        .check_for_early_sandbox_denial()
        .await
        .expect("remote process should start");

        // A closed stdin observes root exit without closing its output streams.
        process.write(b"input").await.expect_err("stdin is closed");
        assert!(process.has_exited());
        process.output_handles().collection_finished.cancel();

        if capture_monitor_output {
            let mut capture = process
                .output_handles()
                .take_monitor_capture()
                .expect("monitor capture should be available");
            assert!(
                tokio::time::timeout(tokio::time::Duration::from_secs(10), capture.recv())
                    .await
                    .is_err(),
                "the final drain grace must not close monitor capture before EOF"
            );
            assert!(!process.output_completed_normally());
            assert!(!process.output_task_finished());
        } else {
            tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
                while !process.output_task_finished() {
                    let _ = tokio::time::timeout(
                        tokio::time::Duration::from_millis(10),
                        process.output_handles().output_closed.cancelled(),
                    )
                    .await;
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("ordinary remote output should finish after the final drain grace");
            assert!(process.output_completed_normally());
        }
    }
}

#[tokio::test]
async fn remote_write_unknown_process_marks_process_exited() {
    let process = remote_process(
        WriteStatus::UnknownProcess,
        /*terminate_error*/ None,
        codex_sandboxing::SandboxType::None,
    )
    .await;

    let err = process
        .write(b"hello")
        .await
        .expect_err("expected write failure");

    assert!(matches!(err, UnifiedExecError::WriteToStdin));
    assert!(process.has_exited());
}

#[tokio::test]
async fn remote_write_closed_stdin_marks_process_exited() {
    let process = remote_process(
        WriteStatus::StdinClosed,
        /*terminate_error*/ None,
        codex_sandboxing::SandboxType::None,
    )
    .await;

    let err = process
        .write(b"hello")
        .await
        .expect_err("expected write failure");

    assert!(matches!(err, UnifiedExecError::WriteToStdin));
    assert!(process.has_exited());
}

#[tokio::test]
async fn fail_and_terminate_preserves_failure_message() {
    let process = remote_process(
        WriteStatus::StdinClosed,
        /*terminate_error*/ None,
        codex_sandboxing::SandboxType::None,
    )
    .await;

    process.fail_and_terminate("network denied".to_string());
    assert!(matches!(
        process.write(b"hello").await,
        Err(UnifiedExecError::WriteToStdin)
    ));
    process
        .terminate_confirmed()
        .await
        .expect("terminate should succeed");
    process.fail_and_terminate("second failure".to_string());

    assert_eq!(
        (
            process.has_exited(),
            process.exit_code(),
            process.failure_message()
        ),
        (true, None, Some("network denied".to_string()))
    );
    let error = process
        .terminate_confirmed()
        .await
        .expect_err("a synthetic failure cannot confirm remote process termination");
    assert!(error.to_string().contains("network denied"));
}

#[test_case::test_case(WriteStatus::UnknownProcess, 7; "unknown_process")]
#[test_case::test_case(WriteStatus::StdinClosed, 7; "closed_stdin")]
#[test_case::test_case(WriteStatus::StdinClosed, 0; "explicit_denial_with_zero_exit_code")]
#[tokio::test(start_paused = true)]
async fn remote_lifecycle_updates_preserve_recovered_exit_state(
    write_status: WriteStatus,
    exit_code: i32,
) {
    let (wake_tx, _wake_rx) = watch::channel(0);
    let process = UnifiedExecProcess::from_exec_server_started(
        StartedExecProcess {
            process: Arc::new(MockExecProcess {
                process_id: "test-process".to_string().into(),
                write_response: WriteResponse {
                    status: write_status,
                },
                read_responses: Mutex::new(VecDeque::from([ReadResponse {
                    chunks: Vec::new(),
                    next_seq: 1,
                    exited: true,
                    exit_code: Some(exit_code),
                    closed: true,
                    failure: None,
                    sandbox_denied: true,
                }])),
                terminate_error: None,
                wake_tx,
                cleanup: mpsc::unbounded_channel().0,
            }),
            sandbox_type: Some(codex_sandboxing::SandboxType::None),
        },
        OutputDrainPolicy::WaitForOutputClosure,
        /*capture_monitor_output*/ false,
    )
    .check_for_early_sandbox_denial()
    .await
    .expect("remote process should start");

    // A rejected write first reports exit without a status. The final read then
    // recovers the executor's actual exit code and sandbox-denial classification.
    process.output_handles().collection_finished.cancel();
    assert!(matches!(
        process.write(b"hello").await,
        Err(UnifiedExecError::WriteToStdin)
    ));
    process.output_handles().output_closed.cancelled().await;

    assert!(matches!(
        process.write(b"hello").await,
        Err(UnifiedExecError::WriteToStdin)
    ));
    process.fail_and_terminate("network denied".to_string());
    process
        .terminate_confirmed()
        .await
        .expect("terminate should succeed");

    assert_eq!(
        (
            process.has_exited(),
            process.exit_code(),
            process.failure_message()
        ),
        (true, Some(exit_code), Some("network denied".to_string()))
    );
    assert!(matches!(
        process
            .check_for_sandbox_denial_with_text("unrelated output")
            .await,
        Err(UnifiedExecError::SandboxDenied { .. })
    ));
}

#[tokio::test]
async fn remote_terminate_confirmed_updates_state_on_success_only() {
#[tokio::test(start_paused = true)]
async fn remote_terminate_confirmed_requires_lifecycle_confirmation_after_ack() {
    let process = remote_process(
        WriteStatus::Accepted,
        Some("terminate unavailable".to_string()),
        codex_sandboxing::SandboxType::None,
    )
    .await;

    let err = process
        .terminate_confirmed()
        .await
        .expect_err("expected terminate failure");

    assert!(matches!(err, UnifiedExecError::ProcessFailed { .. }));
    assert!(!process.has_exited());

    let process = remote_process(
        WriteStatus::Accepted,
        /*terminate_error*/ None,
        codex_sandboxing::SandboxType::None,
    )
    .await;

    let err = process
        .terminate_confirmed()
        .await
        .expect_err("a terminate ACK without Exited and Closed is not confirmation");

    assert!(matches!(err, UnifiedExecError::ProcessFailed { .. }));
    assert!(!process.has_exited());
}

#[tokio::test(start_paused = true)]
async fn remote_terminate_confirmed_times_out_and_preserves_running_state() {
    let process = blocking_terminate_remote_process(/*capture_monitor_output*/ false).await;

    let err = tokio::time::timeout(
        super::process::TERMINATE_CONFIRMATION_TIMEOUT + tokio::time::Duration::from_secs(1),
        process.terminate_confirmed(),
    )
    .await
    .expect("terminate_confirmed should enforce its own timeout")
    .expect_err("blocking termination should fail");

    assert!(matches!(err, UnifiedExecError::ProcessFailed { .. }));
    assert!(!process.has_exited());
}

#[tokio::test]
async fn local_terminate_confirmed_waits_for_observed_driver_exit() {
    let (writer_tx, _writer_rx) = mpsc::channel(1);
    let (stdout_tx, stdout_rx) = broadcast::channel(1);
    drop(stdout_tx);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    let exit_tx = Arc::new(std::sync::Mutex::new(Some(exit_tx)));
    let terminator_exit_tx = Arc::clone(&exit_tx);
    let spawned = codex_utils_pty::spawn_from_driver(codex_utils_pty::ProcessDriver {
        writer_tx,
        stdout_rx,
        stderr_rx: None,
        exit_rx,
        terminator: Some(Box::new(move |_mode| {
            if let Some(exit_tx) = terminator_exit_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = exit_tx.send(137);
            }
            Ok(())
        })),
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });
    let process = UnifiedExecProcess::from_spawned(spawned,
        codex_sandboxing::SandboxType::None,
        /*capture_monitor_output*/ false,);

    process
        .terminate_confirmed()
        .await
        .expect("observed local exit should confirm termination");

    assert!(process.has_exited());
    assert_eq!(process.exit_code(), Some(137));
    assert!(process.output_task_finished());
    assert!(process.output_completed_normally());
}

#[tokio::test(start_paused = true)]
async fn local_terminate_confirmed_retries_when_root_exited_but_output_stayed_open() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let terminator_attempts = Arc::clone(&attempts);
    let (stdout_tx, stdout_rx) = broadcast::channel(1);
    let stdout_tx = Arc::new(std::sync::Mutex::new(Some(stdout_tx)));
    let terminator_stdout_tx = Arc::clone(&stdout_tx);
    let (writer_tx, _writer_rx) = mpsc::channel(1);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    exit_tx
        .send(0)
        .expect("driver exit receiver should be open");
    let spawned = codex_utils_pty::spawn_from_driver(codex_utils_pty::ProcessDriver {
        writer_tx,
        stdout_rx,
        stderr_rx: None,
        exit_rx,
        terminator: Some(Box::new(move |_mode| {
            if terminator_attempts.fetch_add(1, Ordering::SeqCst) == 1 {
                terminator_stdout_tx
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
            }
            Ok(())
        })),
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });
    let process = UnifiedExecProcess::from_spawned(spawned,
        codex_sandboxing::SandboxType::None,
        /*capture_monitor_output*/ true,);
    let mut capture_rx = process
        .output_handles()
        .take_monitor_capture()
        .expect("monitor capture should be available");

    assert!(
        process.has_exited(),
        "the root exit should already be observed"
    );
    let err = process
        .terminate_confirmed()
        .await
        .expect_err("open descendant output should prevent confirmation");
    assert!(matches!(err, UnifiedExecError::ProcessFailed { .. }));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(
        !process
            .output_handles()
            .output_closed.is_cancelled()
    );
    assert_eq!(process.exit_code(), Some(0));

    process
        .terminate_confirmed()
        .await
        .expect("retry should close descendant output and confirm termination");

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        process
            .output_handles()
            .output_closed.is_cancelled()
    );
    while capture_rx.recv().await.is_some() {}
}

#[tokio::test(start_paused = true)]
async fn local_terminate_confirmed_times_out_without_faking_exit_and_can_retry() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let terminator_attempts = Arc::clone(&attempts);
    let (writer_tx, _writer_rx) = mpsc::channel(1);
    let (_stdout_tx, stdout_rx) = broadcast::channel(1);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    let spawned = codex_utils_pty::spawn_from_driver(codex_utils_pty::ProcessDriver {
        writer_tx,
        stdout_rx,
        stderr_rx: None,
        exit_rx,
        terminator: Some(Box::new(move |_mode| {
            terminator_attempts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })),
        writer_handle: None,
        resizer: None,
        #[cfg(windows)]
        tty: false,
    });
    let process = UnifiedExecProcess::from_spawned(spawned,
        codex_sandboxing::SandboxType::None,
        /*capture_monitor_output*/ false,);

    for expected_attempts in 1..=2 {
        let err = process
            .terminate_confirmed()
            .await
            .expect_err("unobserved local exit should not confirm termination");
        assert!(matches!(err, UnifiedExecError::ProcessFailed { .. }));
        assert!(!process.has_exited());
        assert!(!process.cancellation_token().is_cancelled());
        assert_eq!(attempts.load(Ordering::SeqCst), expected_attempts);
    }

    drop(exit_tx);
}

#[tokio::test]
async fn remote_process_preserves_executor_sandbox_type() {
    use codex_sandboxing::SandboxType;
    for sandbox_type in [
        None,
        Some(SandboxType::None),
        Some(SandboxType::LinuxSeccomp),
    ] {
        let process = remote_process(
            WriteStatus::Accepted,
            /*terminate_error*/ None,
            sandbox_type,
        )
        .await;
        assert_eq!(process.sandbox_type(), sandbox_type);
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum TerminationTestRoute {
    DirectPty,
    LocalExecBackend,
}

#[cfg(unix)]
#[test_case::test_case(TerminationTestRoute::DirectPty; "direct_pty")]
#[test_case::test_case(TerminationTestRoute::LocalExecBackend; "default_local_exec_backend")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_confirmed_kills_descendant_after_shell_exit_and_closes_output(
    route: TerminationTestRoute,
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let pid_file = temp_dir.path().join("background.pid");
    let mut env: std::collections::HashMap<String, String> = std::env::vars().collect();
    env.insert(
        "CODEX_MONITOR_TEST_PID_FILE".to_string(),
        pid_file.to_string_lossy().into_owned(),
    );
    let command = vec![
        "-c".to_string(),
        "sleep 300 & bg=$!; printf '%s' \"$bg\" >\"$CODEX_MONITOR_TEST_PID_FILE\"".to_string(),
    ];
    let (process, executor_process) = match route {
        TerminationTestRoute::DirectPty => {
            let spawned = codex_utils_pty::spawn_pipe_process(
                "/bin/sh",
                &command,
                temp_dir.path(),
                &env,
                &None,
                &[],
            )
            .await?;
            (
                UnifiedExecProcess::from_spawned(
                    spawned,
                    codex_sandboxing::SandboxType::None,
                    /*capture_monitor_output*/ true,
                ),
                None,
            )
        }
        TerminationTestRoute::LocalExecBackend => {
            let environment = codex_exec_server::Environment::default_for_tests();
            let mut argv = vec!["/bin/sh".to_string()];
            argv.extend(command);
            let started = environment
                .get_exec_backend()
                .start(codex_exec_server::ExecParams {
                    process_id: "monitor-force-descendant".to_string().into(),
                    metadata: None,
                    argv,
                    cwd: codex_utils_path_uri::PathUri::from_host_native_path(temp_dir.path())?,
                    env_policy: None,
                    shell_snapshot: None,
                    env,
                    tty: false,
                    pipe_stdin: false,
                    arg0: None,
                    sandbox: None,
                    enforce_managed_network: false,
                    managed_network: None,
                    network_proxy: None,
                })
                .await?;
            let executor_process = Arc::clone(&started.process);
            (
                UnifiedExecProcess::from_exec_server_started(
                    started,
                    OutputDrainPolicy::BoundedAfterExit,
                    /*capture_monitor_output*/ true,
                )
                .check_for_early_sandbox_denial()
                .await?,
                Some(executor_process),
            )
        }
    };
    let mut capture_rx = process
        .output_handles()
        .take_monitor_capture()
        .expect("monitor capture should be available");
    let background_pid = tokio::time::timeout(tokio::time::Duration::from_secs(2), async {
        loop {
            if let Ok(contents) = tokio::fs::read_to_string(&pid_file).await
                && let Ok(pid) = contents.parse::<i32>()
            {
                break pid;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for background pid"))?;

    tokio::time::timeout(tokio::time::Duration::from_secs(2), async {
        while !process.has_exited() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for shell root exit"))?;
    assert!(unix_process_exists(background_pid)?);
    assert!(
        !process.output_handles().output_closed.is_cancelled(),
        "the descendant should still hold the output pipes open"
    );

    if let Some(executor_process) = executor_process {
        executor_process.terminate().await?;
        assert!(unix_process_exists(background_pid)?);
        assert!(
        !process.output_handles().output_closed.is_cancelled(),
            "regular executor termination preserves post-root-exit descendants"
        );
    }

    process.terminate_confirmed().await?;

    assert!(
        process
            .output_handles()
            .output_closed.is_cancelled()
    );
    tokio::time::timeout(tokio::time::Duration::from_secs(1), async {
        while capture_rx.recv().await.is_some() {}
    })
    .await
    .map_err(|_| anyhow::anyhow!("monitor capture did not close after termination"))?;
    let descendant_exited = tokio::time::timeout(tokio::time::Duration::from_secs(3), async {
        loop {
            if !unix_process_exists(background_pid).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    if !descendant_exited {
        unsafe {
            libc::kill(background_pid, libc::SIGKILL);
        }
    }
    assert!(
        descendant_exited,
        "background descendant {background_pid} survived confirmed termination"
    );

    // A fully exited process remains safe to terminate repeatedly.
    process.terminate_confirmed().await?;
    Ok(())
}

#[cfg(unix)]
fn unix_process_exists(pid: i32) -> std::io::Result<bool> {
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else if err.raw_os_error() == Some(libc::EPERM) {
        Ok(true)
    } else {
        Err(err)
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_capture_reports_retained_output_gap_from_default_local_exec_backend()
-> anyhow::Result<()> {
    const OUTPUT_BYTES: usize = 8 * 1024 * 1024;
    let directory = tempfile::tempdir()?;
    let environment = codex_exec_server::Environment::default_for_tests();
    let started = environment
        .get_exec_backend()
        .start(codex_exec_server::ExecParams {
            process_id: "monitor-retained-output-gap".to_string().into(),
            metadata: None,
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!("head -c {OUTPUT_BYTES} /dev/zero"),
            ],
            cwd: codex_utils_path_uri::PathUri::from_host_native_path(directory.path())?,
            env_policy: None,
            shell_snapshot: None,
            env: std::env::vars().collect(),
            tty: false,
            pipe_stdin: false,
            arg0: None,
            sandbox: None,
            enforce_managed_network: false,
            managed_network: None,
            network_proxy: None,
        })
        .await?;
    let executor_process = Arc::clone(&started.process);
    let process = UnifiedExecProcess::from_exec_server_started(
        started,
        OutputDrainPolicy::BoundedAfterExit,
        /*capture_monitor_output*/ true,
    )
    .check_for_early_sandbox_denial()
    .await?;
    let mut capture = process
        .output_handles()
        .take_monitor_capture()
        .expect("monitor capture should be available");

    // Hold off archive consumption until the executor has produced more than
    // its retained window. Capture backpressure cannot stop the executor's
    // broadcast producer, so recovery must acknowledge the missing bytes.
    tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
        loop {
            let response = executor_process
                .read(
                    /*after_seq*/ None,
                    /*max_bytes*/ Some(1),
                    /*wait_ms*/ Some(0),
                )
                .await?;
            if response.closed && capture.is_full() {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }
        Ok::<(), codex_exec_server::ExecServerError>(())
    })
    .await??;

    let (gap_reported, captured_bytes) =
        tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
            let mut gap_reported = false;
            let mut captured_bytes = 0;
            while let Some(chunk) = capture.recv().await {
                match chunk {
                    MonitorOutputChunk::Output { bytes, .. } => captured_bytes += bytes.len(),
                    MonitorOutputChunk::StdoutClosed => {}
                    MonitorOutputChunk::ArchiveGap => gap_reported = true,
                }
            }
            (gap_reported, captured_bytes)
        })
        .await?;
    assert!(
        captured_bytes < OUTPUT_BYTES,
        "test must exceed retained output"
    );
    assert!(
        gap_reported,
        "lost executor output must mark the archive incomplete"
    );
    assert!(process.has_exited());
    assert!(process.output_completed_normally());
    assert!(process.output_task_finished());
    Ok(())
}

#[tokio::test]
async fn monitor_capture_is_lossless_and_marks_stdout_beyond_head_tail_capacity() {
    let (capture_tx, mut capture_rx) = monitor_capture_channel(128);
    let output_buffer = Arc::new(Mutex::new(OutputBuffers::default()));
    let output = OutputHandles {
        output_buffer: Arc::clone(&output_buffer),
        output_notify: Arc::new(Notify::new()),
        monitor_capture: Arc::new(std::sync::Mutex::new(Some(capture_tx))),
        monitor_capture_rx: Arc::new(std::sync::Mutex::new(None)),
        output_closed: CancellationToken::new(),
        cancellation_token: CancellationToken::new(),
        drain_policy: OutputDrainPolicy::BoundedAfterExit,
        collection_finished: CancellationToken::new(),
    };
    let (stdout_tx, stdout_rx) = mpsc::channel(2);
    let (stderr_tx, stderr_rx) = mpsc::channel(2);
    let (output_tx, _) = broadcast::channel(2);
    let output_task_finished = Arc::new(AtomicBool::new(false));
    let task = UnifiedExecProcess::spawn_local_output_task(
        stdout_rx,
        stderr_rx,
        watch::channel(Some(true)).1,
        output,
        output_tx,
        Arc::clone(&output_task_finished),
        Arc::new(Notify::new()),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(Notify::new()),
    );
    let stdout = vec![b'o'; crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES + 4096];
    let stderr = b"stderr-only".to_vec();

    stdout_tx
        .send(stdout.clone())
        .await
        .expect("stdout producer should remain open");
    stderr_tx
        .send(stderr.clone())
        .await
        .expect("stderr producer should remain open");
    drop(stdout_tx);
    drop(stderr_tx);
    task.await.expect("output task should finish");
    assert!(output_task_finished.load(Ordering::Acquire));

    let mut captured_stdout = Vec::new();
    let mut captured_stderr = Vec::new();
    while let Some(chunk) = capture_rx.recv().await {
        match chunk {
            MonitorOutputChunk::Output { bytes, is_stdout } if is_stdout => {
                captured_stdout.extend(bytes);
            }
            MonitorOutputChunk::Output { bytes, .. } => captured_stderr.extend(bytes),
            MonitorOutputChunk::StdoutClosed => {}
            MonitorOutputChunk::ArchiveGap => {
                panic!("lossless capture must not report an archive gap")
            }
        }
    }
    assert_eq!(captured_stdout, stdout);
    assert_eq!(captured_stderr, stderr);
    let final_combined = String::from_utf8_lossy(
        &output_buffer
            .lock()
            .await
            .transcript
            .to_bytes_with_omission_marker(),
    )
    .into_owned();
    assert!(final_combined.contains("bytes omitted"));
    // stdout and stderr arrive on independent channels, so their relative
    // ordering is intentionally unspecified even though neither stream may be
    // lost from the combined capture.
    assert!(final_combined.contains("stderr-only"));
}

#[tokio::test]
async fn local_capture_waits_for_reader_completion_after_channels_close() {
    for outcome in [Some(true), Some(false), None] {
        let (capture_tx, mut capture_rx) = monitor_capture_channel(1);
        let output_closed = CancellationToken::new();
        let output_task_finished = Arc::new(AtomicBool::new(false));
        let output = OutputHandles {
            output_buffer: Arc::new(Mutex::new(OutputBuffers::default())),
            output_notify: Arc::new(Notify::new()),
            monitor_capture: Arc::new(std::sync::Mutex::new(Some(capture_tx))),
            monitor_capture_rx: Arc::new(std::sync::Mutex::new(None)),
            output_closed: output_closed.clone(),
            cancellation_token: CancellationToken::new(),
            drain_policy: OutputDrainPolicy::BoundedAfterExit,
            collection_finished: CancellationToken::new(),
        };
        let (stdout_tx, stdout_rx) = mpsc::channel(1);
        let (stderr_tx, stderr_rx) = mpsc::channel(1);
        let (completion_tx, completion_rx) = watch::channel(None);
        let (output_tx, _) = broadcast::channel(1);
        drop(stdout_tx);
        drop(stderr_tx);
        let task = UnifiedExecProcess::spawn_local_output_task(
            stdout_rx,
            stderr_rx,
            completion_rx,
            output,
            output_tx,
            Arc::clone(&output_task_finished),
            Arc::new(Notify::new()),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(Notify::new()),
        );

        assert_eq!(
            capture_rx.recv().await,
            Some(MonitorOutputChunk::StdoutClosed)
        );
        assert!(!output_task_finished.load(Ordering::Acquire));
        assert!(!output_closed.is_cancelled());
        assert_eq!(capture_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));

        if outcome.is_some() {
            let _ = completion_tx.send_replace(outcome);
        }
        drop(completion_tx);
        task.await
            .expect("reader outcome must finish output collection");

        assert!(output_task_finished.load(Ordering::Acquire));
        assert_eq!(output_closed.is_cancelled(), outcome == Some(true));
        assert_eq!(capture_rx.recv().await, None);
    }
}

#[tokio::test]
async fn aborted_local_output_task_does_not_claim_output_eof() {
    let output_closed = CancellationToken::new();
    let output = OutputHandles {
        output_buffer: Arc::new(Mutex::new(OutputBuffers::default())),
        output_notify: Arc::new(Notify::new()),
        monitor_capture: Arc::new(std::sync::Mutex::new(None)),
        monitor_capture_rx: Arc::new(std::sync::Mutex::new(None)),
        output_closed: output_closed.clone(),
        cancellation_token: CancellationToken::new(),
        drain_policy: OutputDrainPolicy::BoundedAfterExit,
        collection_finished: CancellationToken::new(),
    };
    let (_stdout_tx, stdout_rx) = mpsc::channel(1);
    let (_stderr_tx, stderr_rx) = mpsc::channel(1);
    let (output_tx, _) = broadcast::channel(1);
    let output_task_finished = Arc::new(AtomicBool::new(false));
    let task = UnifiedExecProcess::spawn_local_output_task(
        stdout_rx,
        stderr_rx,
        watch::channel(Some(true)).1,
        output,
        output_tx,
        Arc::clone(&output_task_finished),
        Arc::new(Notify::new()),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(Notify::new()),
    );

    task.abort();
    let _ = task.await;

    assert!(!output_closed.is_cancelled());
    assert!(output_task_finished.load(Ordering::Acquire));
}

#[tokio::test]
async fn monitor_stop_unblocks_full_capture_channel() {
    let (capture_tx, mut capture_rx) = monitor_capture_channel(1);
    let output_closed = CancellationToken::new();
    let output = OutputHandles {
        output_buffer: Arc::new(Mutex::new(OutputBuffers::default())),
        output_notify: Arc::new(Notify::new()),
        monitor_capture: Arc::new(std::sync::Mutex::new(Some(capture_tx))),
        monitor_capture_rx: Arc::new(std::sync::Mutex::new(None)),
        output_closed: output_closed.clone(),
        cancellation_token: CancellationToken::new(),
        drain_policy: OutputDrainPolicy::BoundedAfterExit,
        collection_finished: CancellationToken::new(),
    };
    let (stdout_tx, stdout_rx) = mpsc::channel(2);
    let (stderr_tx, stderr_rx) = mpsc::channel(1);
    let (output_tx, _) = broadcast::channel(1);
    let output_task_finished = Arc::new(AtomicBool::new(false));
    let monitor_stop_pending = Arc::new(AtomicUsize::new(0));
    let monitor_stop_pending_notify = Arc::new(Notify::new());
    let task = UnifiedExecProcess::spawn_local_output_task(
        stdout_rx,
        stderr_rx,
        watch::channel(Some(true)).1,
        output,
        output_tx,
        Arc::clone(&output_task_finished),
        Arc::new(Notify::new()),
        Arc::clone(&monitor_stop_pending),
        Arc::clone(&monitor_stop_pending_notify),
    );

    stdout_tx.send(b"first".to_vec()).await.unwrap();
    tokio::time::timeout(tokio::time::Duration::from_secs(1), async {
        while !capture_rx.is_full() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first capture chunk should fill the channel");
    stdout_tx.send(b"second".to_vec()).await.unwrap();
    tokio::task::yield_now().await;

    monitor_stop_pending.store(1, Ordering::Release);
    monitor_stop_pending_notify.notify_waiters();
    drop(stdout_tx);
    drop(stderr_tx);

    tokio::time::timeout(tokio::time::Duration::from_secs(1), task)
        .await
        .expect("monitor stop should release capture backpressure")
        .expect("output task should finish normally");
    assert!(output_task_finished.load(Ordering::Acquire));
    assert!(output_closed.is_cancelled());

    assert_eq!(
        capture_rx.recv().await,
        Some(MonitorOutputChunk::Output {
            bytes: b"first".to_vec(),
            is_stdout: true,
        })
    );
    assert_eq!(
        capture_rx.recv().await,
        Some(MonitorOutputChunk::ArchiveGap),
        "a full capture channel during stop must leave an explicit archive gap"
    );
    assert_eq!(
        capture_rx.recv().await,
        None,
        "the bounded-loss marker must be emitted at most once"
    );
}
#[tokio::test(start_paused = true)]
async fn closed_output_is_classified_without_waiting_for_more_output() {
    use codex_sandboxing::SandboxType;
    for sandbox_type in [SandboxType::None, SandboxType::LinuxSeccomp] {
        let process = remote_process(
            WriteStatus::Accepted,
            /*terminate_error*/ None,
            sandbox_type,
        )
        .await;
        let output = process.output_handles();
        output
            .output_buffer
            .lock()
            .await
            .push_chunk(ExecOutputStream::Stderr, b"permission denied");
        process.terminate_confirmed().await.expect("terminate");
        output.output_closed.cancelled().await;

        let start = tokio::time::Instant::now();
        let result = process.check_for_sandbox_denial().await;
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);
        if sandbox_type == SandboxType::None {
            result.expect("unsandboxed failure is not a sandbox denial");
        } else {
            assert!(matches!(
                result,
                Err(UnifiedExecError::SandboxDenied { .. })
            ));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn output_closing_during_denial_check_wakes_without_timeout() {
    use codex_sandboxing::SandboxType;
    for sandbox_type in [SandboxType::None, SandboxType::LinuxSeccomp] {
        let process = remote_process(
            WriteStatus::Accepted,
            /*terminate_error*/ None,
            sandbox_type,
        )
        .await;
        process
            .output_handles()
            .output_buffer
            .lock()
            .await
            .push_chunk(ExecOutputStream::Stderr, b"permission denied");

        let check = process.check_for_sandbox_denial();
        tokio::pin!(check);
        let start = tokio::time::Instant::now();
        assert!(futures::poll!(check.as_mut()).is_pending());
        process.terminate_confirmed().await.expect("terminate");

        let result = check.await;
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);
        if sandbox_type == SandboxType::None {
            result.expect("unsandboxed failure is not a sandbox denial");
        } else {
            assert!(matches!(
                result,
                Err(UnifiedExecError::SandboxDenied { .. })
            ));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn open_output_preserves_denial_context_timeout() {
    let process = remote_process(
        WriteStatus::Accepted,
        /*terminate_error*/ None,
        codex_sandboxing::SandboxType::None,
    )
    .await;

    let start = tokio::time::Instant::now();
    process
        .check_for_sandbox_denial()
        .await
        .expect("running process is not a sandbox denial");
    assert_eq!(start.elapsed(), std::time::Duration::from_millis(20));
}

//! In-process IPC server coordinating background watchdog and MCP cleanup
//! confirmation with the graphical user interface.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ruum_core::confirm::{
    CleanupConfirmDecision, CleanupConfirmRequest, IpcListenerGuard,
    IpcRequest, IpcResponse, RemoteConnectConfirmDecision,
    RemoteConnectConfirmRequest, handle_ipc_stream, load_or_create_ipc_token,
};
use ruum_core::watchdog_config::ipc_token_path;

/// Events received from external processes over the local IPC channel.
#[derive(Debug)]
pub(crate) enum WatchdogIpcEvent {
    /// External process requests user confirmation for cleanup candidates.
    Confirm {
        request: CleanupConfirmRequest,
        responder: Sender<CleanupConfirmDecision>,
    },
    /// External background poller notified that watchdog state was updated.
    WatchdogUpdated,
    /// External headless process requests showing a desktop notification.
    ShowNotification {
        tag: String,
        title: String,
        body: String,
    },
    /// External notification click handler requests opening/focusing Ruum.
    OpenWindow { tag: String },
    /// External MCP server requests user approval for a remote SSH connection.
    ConfirmRemoteConnect {
        request: RemoteConnectConfirmRequest,
        responder: Sender<RemoteConnectConfirmDecision>,
    },
}

/// Handle to the background IPC server thread.
#[derive(Debug)]
pub(crate) struct WatchdogIpcServer {
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(unix)]
    socket_path: std::path::PathBuf,
    #[cfg(windows)]
    port_path: std::path::PathBuf,
}

impl WatchdogIpcServer {
    /// Start listening on the standard IPC socket/port in a background thread.
    ///
    /// Returns the receiver for [`WatchdogIpcEvent`]s along with the server.
    pub(crate) fn start() -> io::Result<(Self, Receiver<WatchdogIpcEvent>)> {
        let token_path = ipc_token_path().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no ipc.token path")
        })?;
        let token = load_or_create_ipc_token(&token_path)?;

        #[cfg(unix)]
        let socket_path = ruum_core::confirm::resolve_socket_path();
        #[cfg(windows)]
        let socket_path =
            ruum_core::confirm::ipc_port_path().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "no ipc.port path")
            })?;

        let listener = IpcListenerGuard::bind(&socket_path)?;
        Self::start_with_listener(listener, token)
    }

    /// Start the IPC server with an explicit listener guard and token.
    pub(crate) fn start_with_listener(
        listener: IpcListenerGuard,
        token: String,
    ) -> io::Result<(Self, Receiver<WatchdogIpcEvent>)> {
        #[cfg(unix)]
        let socket_path = listener.path().to_path_buf();
        #[cfg(windows)]
        let port_path = listener.port_path().to_path_buf();

        let (tx, rx) = channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancelled);

        let thread = thread::Builder::new()
            .name("ruum-ipc".to_string())
            .spawn(move || {
                run_listener_loop(&listener, &token, &tx, &cancel_flag);
            })?;

        Ok((
            Self {
                cancelled,
                thread: Some(thread),
                #[cfg(unix)]
                socket_path,
                #[cfg(windows)]
                port_path,
            },
            rx,
        ))
    }
}

fn handle_ipc_request(
    req: IpcRequest,
    event_tx: &Sender<WatchdogIpcEvent>,
) -> IpcResponse {
    match req {
        IpcRequest::ConfirmCleanup { request, .. } => {
            let (resp_tx, resp_rx) = channel();
            if event_tx
                .send(WatchdogIpcEvent::Confirm {
                    request,
                    responder: resp_tx,
                })
                .is_err()
            {
                return IpcResponse::ConfirmDecision {
                    decision: CleanupConfirmDecision::Cancelled,
                };
            }
            let decision =
                resp_rx.recv().unwrap_or(CleanupConfirmDecision::Cancelled);
            IpcResponse::ConfirmDecision { decision }
        }
        IpcRequest::ConfirmRemoteConnect { request, .. } => {
            let (resp_tx, resp_rx) = channel();
            if event_tx
                .send(WatchdogIpcEvent::ConfirmRemoteConnect {
                    request,
                    responder: resp_tx,
                })
                .is_err()
            {
                return IpcResponse::RemoteConnectDecision {
                    decision: RemoteConnectConfirmDecision::Denied,
                };
            }
            let decision = resp_rx
                .recv()
                .unwrap_or(RemoteConnectConfirmDecision::Denied);
            IpcResponse::RemoteConnectDecision { decision }
        }
        IpcRequest::NotifyWatchdogUpdate { .. } => {
            let _ = event_tx.send(WatchdogIpcEvent::WatchdogUpdated);
            IpcResponse::Ok
        }
        IpcRequest::ShowNotification {
            tag, title, body, ..
        } => {
            let _ = event_tx.send(WatchdogIpcEvent::ShowNotification {
                tag,
                title,
                body,
            });
            IpcResponse::Ok
        }
        IpcRequest::OpenWindow { tag, .. } => {
            let _ = event_tx.send(WatchdogIpcEvent::OpenWindow { tag });
            IpcResponse::Ok
        }
        IpcRequest::Ping { .. } => IpcResponse::Ok,
    }
}

fn run_listener_loop(
    listener: &IpcListenerGuard,
    token: &str,
    tx: &Sender<WatchdogIpcEvent>,
    cancelled: &AtomicBool,
) {
    while !cancelled.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok(stream) => {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let event_tx = tx.clone();
                let expected_token = token.to_owned();
                let _ = thread::Builder::new()
                    .name("ruum-ipc-worker".to_string())
                    .spawn(move || {
                        let _ =
                            handle_ipc_stream(stream, &expected_token, |req| {
                                Ok(handle_ipc_request(req, &event_tx))
                            });
                    });
            }
            Err(_) if cancelled.load(Ordering::Relaxed) => break,
            Err(_) => {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

impl Drop for WatchdogIpcServer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        // Connect to listener to unblock accept if thread is waiting
        #[cfg(unix)]
        {
            let _ = std::os::unix::net::UnixStream::connect(&self.socket_path);
        }
        #[cfg(windows)]
        {
            if let Ok(content) = std::fs::read_to_string(&self.port_path)
                && let Ok(port) = content.trim().parse::<u16>()
            {
                let _ =
                    std::net::TcpStream::connect(format!("127.0.0.1:{port}"));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruum_core::confirm::{
        CleanupConfirmItem, CleanupConfirmRequest, send_ipc_message,
    };
    use ruum_core::removal::RemovalMode;
    use std::path::PathBuf;

    #[test]
    fn ipc_server_receives_confirm_and_returns_decision() {
        let temp = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        let socket_or_port = temp.path().join("test_server.sock");
        #[cfg(windows)]
        let socket_or_port = temp.path().join("test_server.port");

        let listener =
            IpcListenerGuard::bind(&socket_or_port).expect("bind listener");
        let token = "test_token_ipc_server_verification_12345678".to_string();

        let (server, rx) =
            WatchdogIpcServer::start_with_listener(listener, token.clone())
                .expect("start server");

        let item_path = PathBuf::from("/tmp/cache");
        let request = CleanupConfirmRequest {
            root: PathBuf::from("/tmp"),
            title: "Test Cleanup".to_string(),
            summary: Some("Summary".to_string()),
            items: vec![CleanupConfirmItem {
                path: item_path.clone(),
                bytes: 1024,
                mode: RemovalMode::Trash,
                reason: Some("cache".to_string()),
                git_warning: None,
            }],
            docker_items: Vec::new(),
            docker_permission_hint: None,
        };

        let req_frame = IpcRequest::ConfirmCleanup { token, request };

        let send_handle = std::thread::spawn(move || {
            send_ipc_message(&socket_or_port, &req_frame)
        });

        // GUI thread receives event and responds
        match rx.recv().expect("recv event") {
            WatchdogIpcEvent::Confirm { request, responder } => {
                assert_eq!(request.items.len(), 1);
                responder
                    .send(CleanupConfirmDecision::Confirmed {
                        selected_paths: vec![item_path],
                        selected_docker_targets: Vec::new(),
                    })
                    .expect("send response");
            }
            WatchdogIpcEvent::WatchdogUpdated
            | WatchdogIpcEvent::ShowNotification { .. }
            | WatchdogIpcEvent::OpenWindow { .. }
            | WatchdogIpcEvent::ConfirmRemoteConnect { .. } => {
                panic!("unexpected watchdog notification event");
            }
        }

        let outcome = send_handle.join().unwrap().expect("ipc response");
        match outcome {
            IpcResponse::ConfirmDecision { decision } => {
                assert!(matches!(
                    decision,
                    CleanupConfirmDecision::Confirmed { .. }
                ));
            }
            other => panic!("unexpected response: {other:?}"),
        }

        drop(server);
    }

    #[test]
    fn ipc_server_forwards_show_notification_and_open_window() {
        let temp = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        let socket_or_port = temp.path().join("notif_server.sock");
        #[cfg(windows)]
        let socket_or_port = temp.path().join("notif_server.port");

        let listener =
            IpcListenerGuard::bind(&socket_or_port).expect("bind listener");
        let token = "test_token_ipc_notif_server_1234567890".to_string();

        let (server, rx) =
            WatchdogIpcServer::start_with_listener(listener, token.clone())
                .expect("start server");

        let show_req = IpcRequest::ShowNotification {
            token: token.clone(),
            tag: "ruum.low_disk_space".to_string(),
            title: "Low Space".to_string(),
            body: "Only 2 GB left".to_string(),
        };
        let resp = send_ipc_message(&socket_or_port, &show_req)
            .expect("send show notification");
        assert_eq!(resp, IpcResponse::Ok);

        match rx.recv().expect("recv show notification") {
            WatchdogIpcEvent::ShowNotification { tag, title, body } => {
                assert_eq!(tag, "ruum.low_disk_space");
                assert_eq!(title, "Low Space");
                assert_eq!(body, "Only 2 GB left");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let open_req = IpcRequest::OpenWindow {
            token,
            tag: "ruum.ai_analysis".to_string(),
        };
        let resp = send_ipc_message(&socket_or_port, &open_req)
            .expect("send open window");
        assert_eq!(resp, IpcResponse::Ok);

        match rx.recv().expect("recv open window") {
            WatchdogIpcEvent::OpenWindow { tag } => {
                assert_eq!(tag, "ruum.ai_analysis");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        drop(server);
    }

    #[test]
    fn ipc_server_serves_open_window_and_ping_while_confirm_is_blocked() {
        let temp = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        let socket_or_port = temp.path().join("concurrent.sock");
        #[cfg(windows)]
        let socket_or_port = temp.path().join("concurrent.port");

        let listener =
            IpcListenerGuard::bind(&socket_or_port).expect("bind listener");
        let token = "concurrent_ipc_token_1234567890123456789".to_string();

        let (server, rx) =
            WatchdogIpcServer::start_with_listener(listener, token.clone())
                .expect("start server");

        let confirm_req = IpcRequest::ConfirmCleanup {
            token: token.clone(),
            request: CleanupConfirmRequest {
                root: PathBuf::from("/tmp"),
                title: "Blocked Confirm".to_string(),
                summary: None,
                items: Vec::new(),
                docker_items: Vec::new(),
                docker_permission_hint: None,
            },
        };
        let confirm_endpoint = socket_or_port.clone();
        let confirm_thread = std::thread::spawn(move || {
            send_ipc_message(&confirm_endpoint, &confirm_req)
        });

        // Hold the confirm responder open to simulate user reviewing dialog.
        let held_responder = match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("recv confirm")
        {
            WatchdogIpcEvent::Confirm { responder, .. } => responder,
            other => panic!("unexpected event: {other:?}"),
        };

        // Ping and OpenWindow must NOT block behind the pending ConfirmCleanup!
        let ping_resp = send_ipc_message(
            &socket_or_port,
            &IpcRequest::Ping {
                token: token.clone(),
            },
        )
        .expect("ping while confirm blocked");
        assert_eq!(ping_resp, IpcResponse::Ok);

        let open_resp = send_ipc_message(
            &socket_or_port,
            &IpcRequest::OpenWindow {
                token,
                tag: String::new(),
            },
        )
        .expect("open window while confirm blocked");
        assert_eq!(open_resp, IpcResponse::Ok);

        match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("recv open window")
        {
            WatchdogIpcEvent::OpenWindow { tag } => assert!(tag.is_empty()),
            other => panic!("unexpected event: {other:?}"),
        }

        // Release held responder and confirm clean shutdown without deadlock.
        let _ = held_responder.send(CleanupConfirmDecision::Cancelled);
        let confirm_resp =
            confirm_thread.join().unwrap().expect("confirm reply");
        assert_eq!(
            confirm_resp,
            IpcResponse::ConfirmDecision {
                decision: CleanupConfirmDecision::Cancelled
            }
        );

        drop(server);
    }
}

//! Bridge between the thread-based `foxycat-ipc` server and the compositor's
//! calloop event loop.
//!
//! IPC client threads invoke [`WmIpcHandler::handle_request`], which forwards a
//! command through a calloop channel and waits for the compositor event loop to
//! apply it (broadcasting events via `ServerHandle`) and return a `Response`.

use std::sync::mpsc::{self, Sender as ReplySender};
use std::time::Duration;

use foxycat_ipc::{Command, RequestHandler, Response, error_codes};
use smithay::reexports::calloop::channel::Sender as CalloopSender;

/// A command forwarded from an IPC client thread to the WM event loop.
pub struct IpcCommandRequest {
    pub request_id: u64,
    pub command: Command,
    pub reply: ReplySender<Response>,
}

/// `RequestHandler` installed in `foxycat-ipc`'s server.
#[derive(Clone)]
pub struct WmIpcHandler {
    sender: CalloopSender<IpcCommandRequest>,
}

impl WmIpcHandler {
    pub fn new(sender: CalloopSender<IpcCommandRequest>) -> Self {
        Self { sender }
    }
}

impl RequestHandler for WmIpcHandler {
    fn handle_request(&self, request_id: u64, command: Command) -> Response {
        let (reply_tx, reply_rx) = mpsc::channel();
        let request = IpcCommandRequest {
            request_id,
            command,
            reply: reply_tx,
        };
        if self.sender.send(request).is_err() {
            return Response::error(
                request_id,
                error_codes::INTERNAL_ERROR,
                "compositor event loop is unavailable",
            );
        }
        match reply_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(response) => response,
            Err(error) => Response::error(
                request_id,
                error_codes::INTERNAL_ERROR,
                format!("compositor did not respond: {error}"),
            ),
        }
    }
}

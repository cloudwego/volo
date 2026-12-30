use std::{
    error::Error,
    fmt, io,
    sync::{Arc, Weak},
};

use http::{Method, Version, header::UPGRADE};
use http_body::Body as _;
use http_body_util::BodyExt;
use parking_lot::Mutex;

use super::HyperRequest;
use crate::{body::Body, request::Request};

type Callback = Box<dyn FnOnce() + Send + 'static>;

// Hyper dispatches one HTTP/1 service future at a time, including on a pipelined
// connection. Handles can outlive that future, so every use checks its generation.
#[derive(Default)]
struct Slot {
    generation: u64,
    callback: Option<Callback>,
}

impl Slot {
    fn retire(&mut self) -> Option<Callback> {
        self.generation = self.generation.wrapping_add(1);
        self.callback.take()
    }
}

#[derive(Clone, Default)]
pub(super) struct Connection(Arc<Mutex<Slot>>);

impl Connection {
    fn begin(&self) -> Http1Disconnect {
        let mut slot = self.0.lock();
        let previous = slot.retire();
        let generation = slot.generation;
        drop(slot);
        // Captured values may run arbitrary destructors.
        drop(previous);
        Http1Disconnect {
            slot: Arc::downgrade(&self.0),
            generation,
        }
    }

    pub(super) fn failed(&self, error: &(dyn Error + 'static), rustls: bool) {
        let callback = self.0.lock().retire();
        if let Some(callback) = callback
            && peer_disconnected(error, rustls)
        {
            callback();
        }
    }
}

fn peer_disconnected(mut error: &(dyn Error + 'static), rustls: bool) -> bool {
    loop {
        if let Some(err) = error.downcast_ref::<hyper::Error>() {
            if err.is_parse() || err.is_user() || err.is_shutdown() || err.is_timeout() {
                return false;
            }
            if err.is_incomplete_message() {
                return true;
            }
        }
        if let Some(err) = error.downcast_ref::<io::Error>() {
            // Rustls reports TCP EOF without TLS close_notify as UnexpectedEof.
            // This is not a general disconnect signal for other transports.
            return err.kind() == io::ErrorKind::ConnectionReset
                || (rustls && err.kind() == io::ErrorKind::UnexpectedEof);
        }
        let Some(source) = error.source() else {
            return false;
        };
        error = source;
    }
}

/// Request extension for observing a peer disconnect before the service returns.
///
/// Enable with
/// [`Http1Config::set_disconnect_notifications`](super::protocol::Http1Config::set_disconnect_notifications).
/// HTTP/2, CONNECT and requests with an Upgrade header do not receive this extension.
///
/// A notification means Hyper reported an incomplete message, a connection reset,
/// or (on Rustls) an unexpected EOF without TLS `close_notify` while a response was
/// pending. It does not identify the peer's reason. With half-close disabled,
/// even a peer closing only its write side can trigger it.
/// Cancellation alone, local shutdown and response body failures do not trigger it.
/// Detection is best effort, particularly for TLS and unread request bodies.
///
/// ```
/// use volo_http::{request::Request, server::Http1Disconnect};
///
/// fn observe(req: &Request) {
///     if let Some(signal) = req.extensions().get::<Http1Disconnect>() {
///         signal.register(|| tracing::debug!("peer left before response"));
///     }
/// }
/// ```
#[derive(Clone)]
pub struct Http1Disconnect {
    slot: Weak<Mutex<Slot>>,
    generation: u64,
}

impl fmt::Debug for Http1Disconnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Http1Disconnect")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Http1Disconnect {
    /// Register one synchronous, non-blocking callback for this request.
    ///
    /// Returns `None` if the request has ended or already has an observer. The
    /// callback runs at most once on the connection task, outside the slot lock.
    /// Dropping the registration does not cancel it: Hyper can drop the service
    /// future before returning the connection error.
    pub fn register(
        &self,
        callback: impl FnOnce() + Send + 'static,
    ) -> Option<DisconnectRegistration> {
        let slot = self.slot.upgrade()?;
        let mut slot = slot.lock();
        if slot.generation != self.generation || slot.callback.is_some() {
            return None;
        }
        slot.callback = Some(Box::new(callback));
        Some(DisconnectRegistration(self.clone()))
    }

    pub(super) fn finish(&self) {
        if let Some(slot) = self.slot.upgrade() {
            let mut slot = slot.lock();
            if slot.generation == self.generation {
                let callback = slot.retire();
                drop(slot);
                drop(callback);
            }
        }
    }
}

/// A handle for explicitly ending observation before the outer service completes.
#[derive(Debug)]
pub struct DisconnectRegistration(Http1Disconnect);

impl DisconnectRegistration {
    /// Stop observing this request. A callback already taken by the connection
    /// task may still run. This never affects a later request on the connection.
    pub fn cancel(self) {
        self.0.finish();
    }
}

pub(super) fn prepare(
    connection: Option<&Connection>,
    mut req: HyperRequest,
) -> (Request, Option<Http1Disconnect>) {
    let Some(connection) = connection.filter(|_| {
        matches!(req.version(), Version::HTTP_10 | Version::HTTP_11)
            && req.method() != Method::CONNECT
            && !req.headers().contains_key(UPGRADE)
    }) else {
        return (req.map(Body::from_incoming), None);
    };
    let pending = connection.begin();
    req.extensions_mut().insert(pending.clone());
    let req = req.map(|body| {
        if body.is_end_stream() {
            return Body::from_incoming(body);
        }
        let observer = pending.clone();
        Body::from_body(body.map_err(move |err| {
            observer.finish();
            err
        }))
    });
    (req, Some(pending))
}

#[cfg(test)]
mod tests;

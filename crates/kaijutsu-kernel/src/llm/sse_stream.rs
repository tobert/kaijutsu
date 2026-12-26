//! The stream every server-sent-events provider drives: read an event, hand
//! it to the provider's [`Decoder`], queue what it means, and tell the
//! endpoint how the answer went.

use std::collections::VecDeque;

use futures::StreamExt;
use futures::stream::BoxStream;
use tokio_util::sync::CancellationToken;

use super::endpoint::Slot;
use super::http::{Secret, busy_status};
use super::stream::{SpentUsage, StreamError, StreamErrorKind, StreamEvent};

/// One provider's reading of its event stream.
///
/// The reply ends at the first `Done` or `Error` a decoder returns; the
/// stream reads nothing after it.
pub trait Decoder {
    /// What one server-sent event means. `Err` holds why it did not decode.
    fn decode(&mut self, event: &eventsource_stream::Event) -> Result<Vec<StreamEvent>, String>;

    /// The source closed with the reply still open. A reply that the provider
    /// had said was finished ends whole; any other ends in an `Error`, marked
    /// `transport_eof` when nothing said how it finished.
    fn end_of_stream(&mut self) -> Vec<StreamEvent>;

    /// Whether the provider has started a hosted call that no event has
    /// delivered yet. A provider whose hosted calls arrive whole has none.
    fn hosted_call_open(&self) -> bool {
        false
    }

    /// What the call has spent so far, as the provider reported it.
    fn spent(&self) -> Option<SpentUsage>;
}

type Events = eventsource_stream::EventStream<BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>>;

/// A streaming reply, emitting [`StreamEvent`]s.
///
/// Cancellation: [`Self::cancel`] fires a [`CancellationToken`] that the next
/// [`Self::next_event`] poll observes, dropping the source and emitting
/// `Done { stop_reason: None }`, which the runtime reads as the cancel
/// confirmed.
pub struct SseStream<D> {
    inner: Option<Events>,
    decoder: D,
    pending: VecDeque<StreamEvent>,
    cancel: CancellationToken,
    finished: bool,
    /// Released once the stream finishes. A `Done` tells it the reply
    /// completed.
    slot: Option<Slot>,
    /// Removed from every error this stream emits.
    key: Secret,
}

impl<D: Decoder + Default> SseStream<D> {
    pub(crate) fn from_response(response: reqwest::Response, slot: Option<Slot>, key: Secret) -> Self {
        Self::new(response.bytes_stream().boxed(), slot, key)
    }

    /// Test constructor: drive a fixed byte payload through the same pipeline
    /// as the wire.
    #[cfg(test)]
    pub(crate) fn for_test_bytes(payload: &'static str) -> Self {
        let bytes = futures::stream::iter([Ok(bytes::Bytes::from_static(payload.as_bytes()))]).boxed();
        Self::new(bytes, None, Secret::default())
    }

    fn new(bytes: BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>, slot: Option<Slot>, key: Secret) -> Self {
        use eventsource_stream::Eventsource;
        Self {
            inner: Some(bytes.eventsource()),
            decoder: D::default(),
            pending: VecDeque::new(),
            cancel: CancellationToken::new(),
            finished: false,
            slot,
            key,
        }
    }

    /// Poll for the next event. Returns `None` once the stream is exhausted,
    /// after a `Done` or `Error`.
    pub async fn next_event(&mut self) -> Option<StreamEvent> {
        let mut event = self.next_decoded().await?;
        if let StreamEvent::Error(error) = &mut event {
            self.key.redact_error(error);
        }
        Some(event)
    }

    async fn next_decoded(&mut self) -> Option<StreamEvent> {
        loop {
            if self.finished {
                self.slot = None;
            }
            if let Some(ev) = self.pending.pop_front() {
                return Some(ev);
            }
            if self.finished {
                return None;
            }
            let Some(inner) = self.inner.as_mut() else {
                self.finished = true;
                return None;
            };

            // Bias the select toward cancel so a hard interrupt is observed
            // even when the source is mid-burst.
            let cancel = self.cancel.clone();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.finished = true;
                    self.inner = None;
                    return Some(StreamEvent::Done {
                        stop_reason: None,
                        input_tokens: None,
                        output_tokens: None,
                        extra: None,
                    });
                }
                item = inner.next() => match item {
                    Some(Ok(event)) => match self.decoder.decode(&event) {
                        Ok(events) => self.take(events),
                        Err(e) => self.fail(StreamErrorKind::Protocol, format!("SSE decode: {e}")),
                    },
                    Some(Err(e)) => {
                        // A `Transport` failure is resent. With a hosted
                        // call open it must not be, for the reason
                        // `end_of_stream` leaves such a close unmarked.
                        let kind = if self.decoder.hosted_call_open() {
                            StreamErrorKind::Truncated("hosted_call_open".into())
                        } else {
                            StreamErrorKind::Transport
                        };
                        self.fail(kind, format!("SSE transport: {e}"));
                    }
                    None => {
                        self.inner = None;
                        let tail = self.decoder.end_of_stream();
                        self.take(tail);
                        self.finished = true;
                    }
                }
            }
        }
    }

    /// Queue `events` and tell the slot how the answer went.
    fn take(&mut self, events: Vec<StreamEvent>) {
        for event in &events {
            match event {
                StreamEvent::Done { .. } => {
                    self.finished = true;
                    if let Some(slot) = &self.slot {
                        slot.completed();
                    }
                }
                StreamEvent::Error(error) => {
                    self.finished = true;
                    let Some(slot) = &self.slot else { continue };
                    // A capacity cut and an error that means "too much load"
                    // make other callers wait with this one.
                    if error.kind == StreamErrorKind::CapacityCut {
                        slot.cut();
                    }
                    if let Some(status) = busy_status(&error.kind) {
                        slot.answered_with(status, None);
                    }
                }
                _ => {}
            }
        }
        self.pending.extend(events);
    }

    /// End a stream that broke below the decoder, keeping what the call had
    /// spent.
    fn fail(&mut self, kind: StreamErrorKind, message: String) {
        let mut error = StreamError::new(kind, message);
        if let Some(spent) = self.decoder.spent() {
            error = error.with_usage(spent);
        }
        self.take(vec![StreamEvent::Error(error)]);
    }

    /// Abort the underlying HTTP stream. Idempotent.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

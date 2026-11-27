use rustix::io::Errno;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_log::NormalizeEvent;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

#[derive(Default)]
pub struct SuppressDisconnectRepeats(AtomicBool);

impl<S: Subscriber> Layer<S> for SuppressDisconnectRepeats {
    fn event_enabled(&self, event: &Event<'_>, _: Context<'_, S>) -> bool {
        let metadata = event.normalized_metadata();
        let metadata = metadata.as_ref().unwrap_or_else(|| event.metadata());
        if *metadata.level() != Level::ERROR {
            return true;
        }

        // The SCTK thread can dispatch the same dead connection repeatedly while
        // the main Winit event loop is shutting down. Keep one diagnostic for
        // the shared connection across both loops and the SCTK event source.
        let prefix = match metadata.target() {
            "calloop_wayland_source" => "Error trying to flush the wayland display: ",
            "iced_winit::platform_specific::wayland::event_loop" => "SCTK dispatch error: ",
            "winit_wayland::event_loop" => "Error dispatching event loop: ",
            target if target.starts_with("wayland_backend::") => "Io error: ",
            _ => return true,
        };

        let mut error = DisconnectError {
            prefix,
            found: false,
        };
        event.record(&mut error);
        !error.found || !self.0.swap(true, Ordering::Relaxed)
    }
}

struct DisconnectError {
    prefix: &'static str,
    found: bool,
}

impl Visit for DisconnectError {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let message = format!("{value:?}");
            self.found = message.starts_with(self.prefix)
                && message
                    .rsplit_once(" (os error ")
                    .and_then(|(_, errno)| errno.strip_suffix(')'))
                    .and_then(|errno| errno.parse::<i32>().ok())
                    .is_some_and(|errno| {
                        errno == Errno::PIPE.raw_os_error()
                            || errno == Errno::CONNRESET.raw_os_error()
                    });
        }
    }
}

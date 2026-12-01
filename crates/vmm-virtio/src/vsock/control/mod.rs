// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The CONTROL verb on the vsock host socket.
//!
//! A host peer that sends `CONNECT <port>` is joined to a guest port. A
//! peer that sends `CONTROL` is answered by the VMM itself and reaches
//! no guest. firehyve has no control socket, so this is how an operator
//! reads the machine.
//!
//! ```text
//! open     = "CONTROL" LF
//! banner   = "OK control" LF
//! request  = verb *( SP argument ) LF
//! response = ( "OK" *( SP field ) | "ERR" SP reason ) LF
//! field    = value *( "," value )
//! ```
//!
//! One request per line, one response line back. `snapshot` carries
//! three open files with its line (`SCM_RIGHTS`, see [`fds`]); every
//! other verb carries none. A list answer is
//! `OK <count>` and one field per record; a record is its values
//! joined by commas. No value carries a space or a comma. A response
//! past [`RESPONSE_LINE_MAX`] is one refusal, never a cut list.
//!
//! Who may speak is decided before this module runs: the socket is
//! 0600 in a 0700 directory and the accept loop applies the process
//! peer policy (`vmm_core::unixsock::peercred`). There is no token.
//! The only peer that can reach a path under the zone root is
//! global-zone root, which the policy admits. A request is still
//! hostile input: the line is bounded, nothing parsed from it indexes
//! anything, and a malformed verb changes no state.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slog::warn;

use vmm_core::unixsock::{close_after_write, write_all_bounded};
use vmm_devices::pci::msix::MsixTable;
use vmm_devices::pci::LintrCfg;

use super::device::{
    VirtioVsock, VSOCK_MSIX_VECTORS, VSOCK_NUM_QUEUES, VSOCK_QUEUE_SIZE,
};
use crate::attach::VirtioAttachCtx;
use crate::bits;
use crate::pci::VirtioPciDevice;

mod desktop;
pub mod fds;

pub use desktop::{DesktopRequest, BUTTONS_MASK, SCROLL_MAX};
use fds::RequestFds;

/// Longest request accepted, for the same reason the CONNECT line is
/// capped: a peer that never sends a newline must not make the device
/// read without bound. A request is one verb and at most one number.
const CONTROL_LINE_MAX: usize = 128;

/// Longest body written after a response line. Only `screenshot` has
/// one, and a PNG of the largest display a sandbox offers fits.
pub const RESPONSE_BODY_MAX: usize = 16 * 1024 * 1024;

/// How long a body has to reach the peer: a slot is held while it
/// goes, as for a line, but a body is up to megabytes.
const BODY_BUDGET: Duration = Duration::from_secs(5);

/// Longest response line written back, newline excluded.
///
/// A `cpu-list` on a 256-slot machine is about 5 KiB. An answer above
/// this is a sink bug or a hostile id count, and either way the peer
/// gets one refusal rather than a line with no end.
pub const RESPONSE_LINE_MAX: usize = 16 * 1024;

/// How long a blocked read waits before it looks at the shutdown flag.
/// Without this, halt would wait for the peer instead of the guest.
pub(super) const LINE_POLL: Duration = Duration::from_millis(250);

/// How long a response line has to reach the peer.
///
/// This thread holds one of the capped reader slots. `SO_SNDTIMEO` bounds
/// nothing on illumos, so without this budget a peer that never reads
/// holds the slot for the life of the VM. Enough such peers block every
/// later connection, CONTROL included.
const RESPONSE_BUDGET: Duration = Duration::from_millis(500);

/// How long a peer has to send its opening verb.
///
/// Reader threads are capped, and only the shutdown flag frees a slot
/// held by a peer that connects and says nothing. Enough such peers
/// block every later connection, CONTROL included, for the life of the
/// VM.
pub(super) const HANDSHAKE_BUDGET: Duration = Duration::from_secs(2);

/// How long an established session may stay silent before it closes.
///
/// The session thread holds one of the capped reader slots that every
/// later CONNECT needs. Minutes, not seconds: an operator tool may hold
/// a session open between commands, and a lost session costs only a
/// reconnect.
pub(super) const CONTROL_IDLE_BUDGET: Duration = Duration::from_secs(300);

/// How many CONTROL sessions may run at once.
///
/// The idle budget alone does not stop starvation: a peer that sends one
/// byte inside every budget keeps its slot for ever. The quota is small
/// because one operator tool is the expected caller.
pub(super) const MAX_CONTROL_SESSIONS: usize = 4;

/// Longest value written back for one field. An id comes from the `-s`
/// arguments, so an operator can make it long.
pub const FIELD_MAX: usize = 64;

/// Longest refusal written back. A refusal can quote a value the peer
/// sent, so the line stays bounded.
pub const REASON_MAX: usize = 200;

/// An empty value renders as this, so every record keeps its shape.
const NO_VALUE: &str = "-";

/// One request, as the grammar names it.
///
/// Arguments are parsed here, so a sink never splits text, and a typo is
/// answered as a typo whatever the sink supports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlRequest {
    DeviceList,
    CpuList,
    MemList,
    CpuAdd(u32),
    /// Give the guest this many more bytes.
    MemAdd(u64),
    /// Named so the answer can say why the platform refuses it, rather
    /// than reading as a typo.
    CpuRemove,
    MemRemove,
    /// The machine as a list of `key,value` records.
    Status,
    /// Counters as `key,value` records.
    Metrics,
    /// Stop the VM now. There is no ACPI button in a microVM; a
    /// graceful stop is the guest agent's job over vsock.
    Halt,
    /// Named so the answer can say that, rather than read as a typo.
    Shutdown,
    /// A picture of the display, or input for it.
    Desktop(DesktopRequest),
    /// Stop the vCPUs and drain every device, so the host can take a
    /// consistent copy of the disks.
    Pause,
    /// Run the guest again after `pause` or `snapshot`.
    Resume,
    /// Start the vCPUs of a VM restored from a snapshot. The host
    /// sends this once it is ready to give the guest its new identity.
    Release,
    /// Save the VM into the three files that come with the line, then
    /// do what the argument says.
    Snapshot(SnapshotThen),
}

/// What `snapshot` does once the files are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotThen {
    /// Stay paused until `resume` or `halt`. The default.
    Hold,
    /// Run the guest again.
    Resume,
    /// Stop the VM, as `halt` does.
    Exit,
}

/// The files `snapshot` writes, in the order the peer sends them.
///
/// The host opens them: after the privilege lock this process cannot
/// open a path for writing.
#[derive(Debug)]
pub struct SnapshotFiles {
    /// The guest memory image.
    pub memory: File,
    /// The device and vCPU state.
    pub state: File,
    /// The manifest, which the host renames into place last.
    pub manifest: File,
}

/// How many files `snapshot` takes.
pub const SNAPSHOT_FILES: usize = 3;

/// Why `device-add` and `device-remove` answer `ERR`.
pub const NO_DEVICE_ADD: &str = "device-add is not supported: the device \
    set is fixed at boot, and after the privilege lock no host file can \
    be opened";
pub const NO_DEVICE_REMOVE: &str = "device-remove is not supported: the \
    device set is fixed at boot";

impl ControlRequest {
    /// Parse one request line. The error is the reason the line is
    /// refused, ready for the wire.
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut fields = line.split_whitespace();
        // A match guard cannot advance the iterator, so read all three
        // first. A `-s` spec has no space, so one field is a whole spec
        // and a second field makes the request malformed.
        let verb = fields.next().unwrap_or("");
        let argument = fields.next();
        let extra = fields.next();

        match (verb, argument, extra) {
            ("device-list", None, _) => Ok(Self::DeviceList),
            ("cpu-list", None, _) => Ok(Self::CpuList),
            ("mem-list", None, _) => Ok(Self::MemList),
            ("status", None, _) => Ok(Self::Status),
            ("metrics", None, _) => Ok(Self::Metrics),
            ("halt", None, _) => Ok(Self::Halt),
            ("shutdown", None, _) => Ok(Self::Shutdown),
            ("pause", None, _) => Ok(Self::Pause),
            ("resume", None, _) => Ok(Self::Resume),
            ("release", None, _) => Ok(Self::Release),
            ("snapshot", None, _) => Ok(Self::Snapshot(SnapshotThen::Hold)),
            ("snapshot", Some(then), None) => match then {
                "hold" => Ok(Self::Snapshot(SnapshotThen::Hold)),
                "resume" => Ok(Self::Snapshot(SnapshotThen::Resume)),
                "exit" => Ok(Self::Snapshot(SnapshotThen::Exit)),
                other => Err(format!(
                    "snapshot takes hold, resume or exit, not {}",
                    value(other)
                )),
            },
            ("snapshot", Some(_), Some(_)) => {
                Err("snapshot takes one argument".to_string())
            }
            (verb, _, _) if desktop::is_desktop_verb(verb) => {
                desktop::parse(line).map(Self::Desktop)
            }
            // Refused at the grammar, so no binary can wire them back
            // without changing the contract every client reads.
            ("device-add", _, _) => Err(NO_DEVICE_ADD.to_string()),
            ("device-remove", _, _) => Err(NO_DEVICE_REMOVE.to_string()),
            // The id is never used as an index: the engine range-checks
            // it as well.
            ("cpu-add", Some(id), None) => id
                .parse()
                .map(Self::CpuAdd)
                .map_err(|_| format!("{} is not a CPU id", value(id))),
            ("mem-add", Some(bytes), None) => {
                bytes.parse().map(Self::MemAdd).map_err(|_| {
                    format!("{} is not a size in bytes", value(bytes))
                })
            }
            ("cpu-remove", _, _) => Ok(Self::CpuRemove),
            ("mem-remove", _, _) => Ok(Self::MemRemove),
            ("", _, _) => Err("empty request".to_string()),
            (
                "device-list" | "cpu-list" | "mem-list" | "status" | "metrics"
                | "halt" | "shutdown" | "pause" | "resume" | "release",
                Some(_),
                _,
            ) => Err(format!("{} takes no argument", value(verb))),
            ("cpu-add" | "mem-add", None, _) => {
                Err(format!("{} needs one argument", value(verb)))
            }
            ("cpu-add" | "mem-add", Some(_), Some(_)) => {
                Err(format!("{} takes one argument", value(verb)))
            }
            _ => Err(format!("unknown command {}", value(verb))),
        }
    }
}

/// One answer. A record is its values joined by commas, and the reply
/// is `OK` and the records joined by spaces, or `ERR` and a reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlReply {
    Ok(Vec<Vec<String>>),
    Refused(String),
    /// `OK` and one record whose last value is the body's length, then
    /// the body.
    Body(Vec<String>, Vec<u8>),
}

impl ControlReply {
    /// `OK` and one record.
    pub fn record(values: impl IntoIterator<Item = String>) -> Self {
        Self::Ok(vec![values.into_iter().collect()])
    }

    /// `OK <count>` and then one record each.
    pub fn list(records: Vec<Vec<String>>) -> Self {
        let mut out = Vec::with_capacity(records.len() + 1);
        out.push(vec![records.len().to_string()]);
        out.extend(records);
        Self::Ok(out)
    }

    pub fn refused(reason: impl Into<String>) -> Self {
        Self::Refused(reason.into())
    }

    /// `OK` and `values` with the length of `body` after them, then
    /// `body`. One past [`RESPONSE_BODY_MAX`] is refused instead.
    pub fn with_body(
        values: impl IntoIterator<Item = String>,
        body: Vec<u8>,
    ) -> Self {
        if body.len() > RESPONSE_BODY_MAX {
            return Self::refused(format!(
                "response body exceeds {RESPONSE_BODY_MAX} bytes"
            ));
        }
        let mut record: Vec<String> = values.into_iter().collect();
        record.push(body.len().to_string());
        Self::Body(record, body)
    }

    /// The response line, with every value and the reason bounded and
    /// stripped down to what a terminal can show.
    ///
    /// A line past [`RESPONSE_LINE_MAX`] is replaced, not cut: a cut
    /// list would read as a shorter, valid list.
    pub fn render(&self) -> String {
        let line = match self {
            Self::Ok(records) => {
                let mut out = String::from("OK");
                for record in records {
                    out.push(' ');
                    let record: Vec<String> =
                        record.iter().map(|v| value(v)).collect();
                    out.push_str(&record.join(","));
                    if out.len() > RESPONSE_LINE_MAX {
                        break;
                    }
                }
                out
            }
            Self::Refused(reason) => format!("ERR {}", clean_reason(reason)),
            Self::Body(record, _) => {
                let record: Vec<String> =
                    record.iter().map(|v| value(v)).collect();
                format!("OK {}", record.join(","))
            }
        };
        if line.len() > RESPONSE_LINE_MAX {
            format!("ERR response exceeds {RESPONSE_LINE_MAX} bytes")
        } else {
            line
        }
    }
}

/// One value, safe to put on the wire.
///
/// The grammar separates records by spaces and values by commas, and an
/// operator reads the answer on a terminal. So a value that came from
/// the command line keeps only plain characters, and the length is
/// capped.
fn value(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .take(FIELD_MAX)
        .map(|c| {
            if c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '@' | ':')
            {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        NO_VALUE.to_string()
    } else {
        cleaned
    }
}

/// One refusal, safe to put on the wire.
///
/// A refusal can quote a value the peer sent, so the text is capped and
/// stripped down to printable ASCII. Spaces stay: the grammar makes a
/// refusal one reason, not a record.
fn clean_reason(reason: &str) -> String {
    reason
        .chars()
        .take(REASON_MAX)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Answers one control request.
///
/// Implemented by the VMM binary, which owns the device registry and the
/// CPU and memory configuration. The device knows the framing and
/// nothing else.
pub trait ControlSink: Send + Sync {
    /// Every request but `snapshot`, which goes to [`Self::snapshot`]
    /// with its files.
    fn handle(&self, request: ControlRequest) -> ControlReply;

    /// Save the VM into `files`.
    fn snapshot(
        &self,
        _then: SnapshotThen,
        _files: SnapshotFiles,
    ) -> ControlReply {
        ControlReply::refused(NO_SNAPSHOT)
    }
}

/// Why a sink with no snapshot path answers `ERR`.
pub const NO_SNAPSHOT: &str = "snapshot is not supported by this VMM";

/// One request line in, one response line out, with no newline.
pub fn answer_line(sink: &dyn ControlSink, line: &str) -> String {
    answer(sink, line).0
}

/// One request line in: the response line, with no newline, and the
/// body that follows it when the answer has one.
pub fn answer(sink: &dyn ControlSink, line: &str) -> (String, Option<Vec<u8>>) {
    answer_request(sink, line, RequestFds::default())
}

/// One request line and the descriptors that came with it, answered as
/// [`answer`] does.
pub fn answer_request(
    sink: &dyn ControlSink,
    line: &str,
    fds: RequestFds,
) -> (String, Option<Vec<u8>>) {
    let reply = reply_to(sink, line, fds);
    let line = reply.render();
    match reply {
        // A line too long to send is a refusal, and a refusal has no body.
        ControlReply::Body(_, body) if line.starts_with("OK ") => {
            (line, Some(body))
        }
        _ => (line, None),
    }
}

/// A verb that takes no descriptors refuses any, and every descriptor
/// not handed to the sink is closed here.
fn reply_to(
    sink: &dyn ControlSink,
    line: &str,
    fds: RequestFds,
) -> ControlReply {
    let request = match ControlRequest::parse(line.trim()) {
        Ok(request) => request,
        Err(reason) => return ControlReply::refused(reason),
    };
    if fds.overflowed() {
        return ControlReply::refused(format!(
            "a request carries at most {} descriptors",
            fds::REQUEST_FDS_MAX
        ));
    }
    match request {
        ControlRequest::Snapshot(then) => {
            if fds.len() != SNAPSHOT_FILES {
                return ControlReply::refused(format!(
                    "snapshot needs {SNAPSHOT_FILES} open files (memory, \
                     state, manifest) sent with the line, got {}",
                    fds.len()
                ));
            }
            let mut files = fds.into_files().into_iter();
            let (Some(memory), Some(state), Some(manifest)) =
                (files.next(), files.next(), files.next())
            else {
                return ControlReply::refused("snapshot files went missing");
            };
            sink.snapshot(
                then,
                SnapshotFiles {
                    memory,
                    state,
                    manifest,
                },
            )
        }
        _ if !fds.is_empty() => {
            ControlReply::refused("this request takes no descriptors")
        }
        request => sink.handle(request),
    }
}

/// The device's sink, filled in after the device exists.
///
/// The sink reads the device registry, and the registry is not complete
/// until every device is attached, so the binary installs it once the
/// attach pass returns. Until then a CONTROL request is refused.
#[derive(Clone, Default)]
pub struct ControlSlot {
    sink: Arc<Mutex<Option<Arc<dyn ControlSink>>>>,
}

impl ControlSlot {
    /// Install the sink. Called once, at startup.
    pub fn install(&self, sink: Arc<dyn ControlSink>) {
        // No panic on a host-facing path. A panic cannot leave the one
        // `Option` half written, so install through the poison rather
        // than drop the sink.
        let mut slot = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(sink);
    }

    /// The installed sink, or `None` while the slot is empty.
    pub fn sink(&self) -> Option<Arc<dyn ControlSink>> {
        // No panic on a host-facing path: a poisoned lock reads as an
        // empty slot, which the caller refuses cleanly.
        self.sink.lock().ok().and_then(|guard| guard.clone())
    }
}

/// Build a virtio-vsock device and its PCI transport, and hand back the
/// control slot.
///
/// The same wiring as [`crate::attach::virtio_vsock`], plus the slot.
/// The device moves into the transport, so the slot is only reachable
/// here.
pub fn attach_with_control(
    socket_path: &Path,
    guest_cid: u64,
    lintr: Option<LintrCfg>,
    ctx: &VirtioAttachCtx<'_>,
    log: &slog::Logger,
) -> anyhow::Result<(Arc<VirtioPciDevice<VirtioVsock>>, ControlSlot)> {
    let vsock = VirtioVsock::new(
        socket_path,
        guest_cid,
        Arc::clone(ctx.physmap),
        log.clone(),
    )?;
    let cfg_size = vsock.config_size();
    let control = vsock.control_slot();

    let msix = Arc::new(MsixTable::new(VSOCK_MSIX_VECTORS, ctx.msi_sink()));

    let pci_dev = VirtioPciDevice::new(
        vsock,
        bits::VIRTIO_DEV_TYPE_VSOCK,
        VSOCK_NUM_QUEUES,
        VSOCK_QUEUE_SIZE,
        cfg_size,
        lintr,
        Arc::clone(ctx.physmap),
        Arc::clone(ctx.bus_pio),
        Arc::clone(ctx.bus_mmio),
        Some(msix),
    );

    // Only the receive queue completes out of band; the transport
    // raises for the transmit queue on its own.
    pci_dev.device().install_interrupt(pci_dev.backend_intr());

    Ok((pci_dev, control))
}

/// What one read of a peer's line produced.
pub(super) enum LineRead {
    Line(String),
    TooLong,
    NotUtf8,
    Closed,
}

/// Read one line from a host peer, bounded in length and in time.
///
/// The reader arms [`LINE_POLL`] on the stream itself, not the caller.
/// A connection the device has not registered yet is out of reach of
/// the halt sweep, so a silent peer would otherwise park the thread for
/// the life of the VM.
///
/// `deadline` bounds the whole read, which the poll does not. Without
/// one, a silent peer holds the thread until the VM shuts down.
///
/// Read one byte at a time, not through a `BufReader`. A `BufReader`
/// reads a whole block and drops any bytes the peer pipelined after the
/// newline.
pub(super) fn read_line_bounded(
    stream: &mut UnixStream,
    shutdown: &AtomicBool,
    max: usize,
    deadline: Option<Instant>,
) -> LineRead {
    read_line_with(stream, shutdown, max, deadline, |stream, byte| {
        stream.read(byte)
    })
}

/// [`read_line_bounded`], with each byte read by `read_byte`.
fn read_line_with(
    stream: &mut UnixStream,
    shutdown: &AtomicBool,
    max: usize,
    deadline: Option<Instant>,
    mut read_byte: impl FnMut(&mut UnixStream, &mut [u8; 1]) -> io::Result<usize>,
) -> LineRead {
    if stream.set_read_timeout(Some(LINE_POLL)).is_err() {
        return LineRead::Closed;
    }
    let mut line: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if shutdown.load(Ordering::Acquire) {
            return LineRead::Closed;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return LineRead::Closed;
        }
        match read_byte(stream, &mut byte) {
            Ok(0) => return LineRead::Closed,
            Ok(_) => {
                if byte[0] == b'\n' {
                    return match String::from_utf8(line) {
                        Ok(text) => LineRead::Line(text),
                        Err(_) => LineRead::NotUtf8,
                    };
                }
                if line.len() >= max {
                    return LineRead::TooLong;
                }
                line.push(byte[0]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(_) => return LineRead::Closed,
        }
    }
}

/// One line of a sink's answer.
///
/// An embedded newline would put two lines on the wire for one request
/// and desynchronise every later exchange, so only the first line goes
/// out.
fn framed(answer: &str) -> &str {
    answer.split(['\r', '\n']).next().unwrap_or("")
}

/// Send one response line, and give up on a peer that will not take it.
///
/// The newline goes in the same write as the line, so one response
/// costs one budget and a stalled peer cannot leave a partial line.
///
/// [`write_all_bounded`] polls for space and then sends, so a second
/// writer on the same socket breaks the bound. [`run_control_session`]
/// takes the socket by value, this module never clones it, and the
/// CONTROL verb keeps it out of the device socket table. The `&mut`
/// enforces the single writer.
fn write_line(stream: &mut UnixStream, line: &str) -> io::Result<()> {
    let mut out = Vec::with_capacity(line.len() + 1);
    out.extend_from_slice(line.as_bytes());
    out.push(b'\n');
    write_all_bounded(stream, &out, RESPONSE_BUDGET)
}

/// Serve control requests until the peer closes or the device halts.
pub(super) fn run_control_session(
    slot: &ControlSlot,
    shutdown: &AtomicBool,
    mut stream: UnixStream,
    log: &slog::Logger,
    idle_budget: Duration,
) {
    serve_control_session(slot, shutdown, &mut stream, log, idle_budget);
    // Halt does not wait for a peer to close.
    if !shutdown.load(Ordering::Acquire) {
        close_after_write(stream, RESPONSE_BUDGET);
    }
}

fn serve_control_session(
    slot: &ControlSlot,
    shutdown: &AtomicBool,
    stream: &mut UnixStream,
    log: &slog::Logger,
    idle_budget: Duration,
) {
    // Each refusal below writes one line and closes. The write is best
    // effort: the peer may already be gone, and there is nothing else to
    // report to.
    let Some(sink) = slot.sink() else {
        warn!(log, "vsock CONTROL refused; no control sink installed");
        let _ = write_line(stream, "ERR control interface not available");
        return;
    };
    if write_line(stream, "OK control").is_err() {
        return;
    }

    loop {
        // An established session may idle between requests, but not
        // without end: this thread holds one of the capped reader
        // slots, and a peer that never speaks again must give it back.
        let mut fds = RequestFds::default();
        match read_line_with(
            stream,
            shutdown,
            CONTROL_LINE_MAX,
            Some(Instant::now() + idle_budget),
            |stream, byte| fds::recv_byte(stream, byte, &mut fds),
        ) {
            LineRead::Line(request) => {
                let (line, body) = answer_request(sink.as_ref(), &request, fds);
                if write_line(stream, framed(&line)).is_err() {
                    return;
                }
                if let Some(body) = body {
                    if write_all_bounded(stream, &body, BODY_BUDGET).is_err() {
                        return;
                    }
                }
            }
            // A truncated request cannot be resynchronised, so the
            // connection ends rather than acting on half a line.
            LineRead::TooLong => {
                let _ = write_line(stream, "ERR request line too long");
                return;
            }
            LineRead::NotUtf8 => {
                let _ = write_line(stream, "ERR request is not text");
                return;
            }
            LineRead::Closed => return,
        }
    }
}

#[cfg(test)]
mod tests;

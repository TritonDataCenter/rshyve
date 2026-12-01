// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io::{BufRead, BufReader, Read, Write};
use std::thread;

use super::*;

/// Assert the server ended the session.
///
/// A close that leaves bytes unread in the receive queue makes the
/// kernel send RST instead of FIN, so the peer reads
/// ConnectionReset rather than a clean end of file. Linux does
/// this; illumos and macOS report the clean end. The server will
/// not drain a hostile peer's unbounded input before closing, so
/// both answers mean the same thing.
fn assert_session_closed(reader: &mut impl BufRead) {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
        other => panic!("expected a closed session, got {other:?}"),
    }
}

/// Names the request it was given, so a test sees the exact
/// request the device passed on.
struct EchoSink;

impl ControlSink for EchoSink {
    fn handle(&self, request: ControlRequest) -> ControlReply {
        match request {
            ControlRequest::DeviceList => {
                ControlReply::record(["device-list".to_string()])
            }
            other => ControlReply::refused(format!("{other:?}")),
        }
    }
}

/// Answers with a value holding a newline, which the rendering
/// must not let out as a second line.
struct TwoLineSink;

impl ControlSink for TwoLineSink {
    fn handle(&self, _request: ControlRequest) -> ControlReply {
        ControlReply::record(["first\nsmuggled".to_string()])
    }
}

/// Answers with a line at the response cap, so a few pipelined
/// requests fill any socket buffer.
struct BulkSink;

impl ControlSink for BulkSink {
    fn handle(&self, _request: ControlRequest) -> ControlReply {
        ControlReply::list(vec![
            vec!["x".repeat(FIELD_MAX)];
            RESPONSE_LINE_MAX / (FIELD_MAX + 1) - 2
        ])
    }
}

fn null_log() -> slog::Logger {
    slog::Logger::root(slog::Discard, slog::o!())
}

/// Start a session over one end of a socket pair and give the test
/// the other end plus the thread to join. The peer has not spoken.
fn session_with_idle(
    slot: &ControlSlot,
    shutdown: Arc<AtomicBool>,
    idle: Duration,
) -> (UnixStream, thread::JoinHandle<()>) {
    let (client, server) = UnixStream::pair().expect("socketpair");
    let slot = slot.clone();
    let handle = thread::spawn(move || {
        run_control_session(&slot, &shutdown, server, &null_log(), idle);
    });
    (client, handle)
}

fn session_raw(
    slot: &ControlSlot,
    shutdown: Arc<AtomicBool>,
) -> (UnixStream, thread::JoinHandle<()>) {
    session_with_idle(slot, shutdown, CONTROL_IDLE_BUDGET)
}

/// One line, read a byte at a time so nothing pipelined behind it
/// is taken off the socket.
fn read_line_raw(stream: &mut UnixStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => break,
            Ok(1) => line.push(byte[0]),
            other => panic!("the line ended early: {other:?}"),
        }
    }
    String::from_utf8(line).expect("text")
}

/// A session past the banner.
fn session(
    slot: &ControlSlot,
    shutdown: Arc<AtomicBool>,
) -> (UnixStream, thread::JoinHandle<()>) {
    let (mut client, handle) = session_raw(slot, shutdown);
    assert_eq!(read_line_raw(&mut client), "OK control");
    (client, handle)
}

fn installed(sink: Arc<dyn ControlSink>) -> ControlSlot {
    let slot = ControlSlot::default();
    slot.install(sink);
    slot
}

#[test]
fn control_with_no_sink_is_refused_and_closed() {
    let slot = ControlSlot::default();
    let (client, handle) = session_raw(&slot, Arc::new(AtomicBool::new(false)));

    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).expect("one line");

    assert_eq!(line, "ERR control interface not available\n");
    // Refused means closed: no second line follows.
    line.clear();
    assert_eq!(reader.read_line(&mut line).expect("eof"), 0);
    handle.join().expect("session thread");
}

/// The first request is served straight after the banner: the peer
/// gate ran in the accept loop, and there is no second proof.
#[test]
fn the_first_request_after_the_banner_is_served() {
    let slot = installed(Arc::new(EchoSink));
    let (mut client, handle) =
        session_raw(&slot, Arc::new(AtomicBool::new(false)));

    assert_eq!(read_line_raw(&mut client), "OK control");
    write_line(&mut client, "device-list").expect("request");
    assert_eq!(read_line_raw(&mut client), "OK device-list");
    // `auth` is not a verb any more, so it is a typo like any other.
    write_line(&mut client, "auth whatever").expect("request");
    assert_eq!(read_line_raw(&mut client), "ERR unknown command auth");
    drop(client);
    handle.join().expect("session thread");
}

#[test]
fn a_request_round_trips_through_the_sink() {
    let slot = installed(Arc::new(EchoSink));
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));

    write_line(&mut client, "device-list").expect("request");
    let mut reader = BufReader::new(client.try_clone().expect("clone"));
    let mut answer = String::new();
    reader.read_line(&mut answer).expect("answer");

    assert_eq!(answer, "OK device-list\n");
    drop(client);
    drop(reader);
    handle.join().expect("session thread");
}

#[test]
fn an_empty_request_still_gets_one_answer() {
    // One response per request, so a bare newline is answered rather
    // than leaving the client waiting.
    let slot = installed(Arc::new(EchoSink));
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));

    write_line(&mut client, "   ").expect("request");
    let mut reader = BufReader::new(client.try_clone().expect("clone"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("answer");

    assert_eq!(line, "ERR empty request\n");
    drop(client);
    drop(reader);
    handle.join().expect("session thread");
}

#[test]
fn an_over_long_request_is_refused_and_closed() {
    let slot = installed(Arc::new(EchoSink));
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));

    // No newline anywhere in it: the cap is the only thing that ends
    // the read.
    client
        .write_all(&vec![b'x'; CONTROL_LINE_MAX * 2])
        .expect("request");
    let mut reader = BufReader::new(client.try_clone().expect("clone"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("answer");

    assert_eq!(line, "ERR request line too long\n");
    // The capped read left the rest of the request unread, so this
    // close is the RST case assert_session_closed documents.
    assert_session_closed(&mut reader);
    handle.join().expect("session thread");
}

#[test]
fn a_request_that_is_not_text_is_refused() {
    let slot = installed(Arc::new(EchoSink));
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));

    client.write_all(&[0xff, 0xfe, b'\n']).expect("request");
    let mut reader = BufReader::new(client.try_clone().expect("clone"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("answer");

    assert_eq!(line, "ERR request is not text\n");
    handle.join().expect("session thread");
}

#[test]
fn a_two_line_answer_cannot_desynchronise_the_stream() {
    let slot = installed(Arc::new(TwoLineSink));
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));

    write_line(&mut client, "device-list").expect("request");
    let mut reader = BufReader::new(client.try_clone().expect("clone"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("answer");

    assert_eq!(line, "OK first_smuggled\n");
    drop(client);
    drop(reader);
    handle.join().expect("session thread");
}

/// A peer that asks and never listens must not keep the session.
///
/// The session thread is one of the capped reader slots, so a write
/// with no end here closes the socket to every other client for the
/// life of the VM.
#[test]
fn a_peer_that_never_reads_its_answer_loses_the_session() {
    let slot = installed(Arc::new(BulkSink));
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));

    // Nothing here reads the socket after the auth: the answers
    // have to fill it. Each is near the response cap, so a few
    // hundred exceed any socket buffer.
    client
        .write_all(&b"device-list\n".repeat(256))
        .expect("request");

    // The session is the thing under test, so it cannot be joined
    // here. One that never ended would park the test run.
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(handle.join().is_ok());
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Ok(true),
        "the session must end on its write budget, not on the peer"
    );

    // The peer stays open until here. One that closed would end
    // the write on a broken pipe, which is not the case under test.
    drop(client);
}

#[test]
fn halt_ends_an_idle_session() {
    // The reader wakes on its own to look at the flag, so a session
    // an operator left open does not hold up teardown.
    let slot = installed(Arc::new(EchoSink));
    let shutdown = Arc::new(AtomicBool::new(false));
    let (client, handle) = session(&slot, Arc::clone(&shutdown));

    shutdown.store(true, Ordering::Release);

    handle.join().expect("session thread ends on the flag");
    drop(client);
}

/// An established session used to read with no deadline at all, so
/// a peer that opened CONTROL and then said nothing held one of the
/// capped reader slots until the VM shut down. Enough such peers and
/// every later CONNECT was refused in silence.
#[test]
fn an_idle_session_loses_its_slot() {
    let slot = installed(Arc::new(EchoSink));
    let shutdown = Arc::new(AtomicBool::new(false));
    let (mut client, handle) = session_with_idle(
        &slot,
        Arc::clone(&shutdown),
        Duration::from_millis(50),
    );
    assert_eq!(read_line_raw(&mut client), "OK control");

    // Nothing is sent from here, and the shutdown flag stays clear:
    // only the idle budget can end this.
    let mut reader = BufReader::new(client);
    assert_session_closed(&mut reader);
    handle
        .join()
        .expect("session thread ends on its idle budget");
    assert!(!shutdown.load(Ordering::Acquire));
}

/// A peer that sends nothing must not park the thread.
///
/// The reader owns its own poll timeout, so a caller that forgets to
/// arm one still gets a bounded read. A connection that is not in
/// the socket table yet is out of reach of the halt sweep, so
/// nothing else would wake it.
#[test]
fn a_silent_peer_does_not_park_the_reader() {
    let (_client, mut server) = UnixStream::pair().expect("socketpair");
    let shutdown = Arc::new(AtomicBool::new(false));

    let flag = Arc::clone(&shutdown);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        flag.store(true, Ordering::Release);
    });

    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let got =
            read_line_bounded(&mut server, &shutdown, CONTROL_LINE_MAX, None);
        let _ = tx.send(matches!(got, LineRead::Closed));
    });

    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Ok(true),
        "the read must end on the flag, not on the peer"
    );
}

/// The CONNECT path caps its opening line far shorter than a
/// control request, so the bound has to be the caller's to pick.
#[test]
fn the_line_cap_is_the_callers_to_pick() {
    let (mut client, mut server) = UnixStream::pair().expect("socketpair");
    let shutdown = Arc::new(AtomicBool::new(false));
    client.write_all(b"12345678\n").expect("write");

    assert!(matches!(
        read_line_bounded(&mut server, &shutdown, 4, None),
        LineRead::TooLong
    ));
}

#[test]
fn only_the_first_line_of_an_answer_is_framed() {
    assert_eq!(framed("OK 1 a,b,c"), "OK 1 a,b,c");
    assert_eq!(framed("OK first\nERR smuggled"), "OK first");
    assert_eq!(framed("OK first\r\nERR smuggled"), "OK first");
    assert_eq!(framed("\nERR smuggled"), "");
}

/// A list past the cap is one refusal, never a shorter list that
/// a client would read as complete.
#[test]
fn an_answer_past_the_response_cap_is_refused_whole() {
    let big = ControlReply::list(vec![vec!["x".repeat(FIELD_MAX)]; 20_000]);
    let line = big.render();
    assert_eq!(
        line,
        format!("ERR response exceeds {RESPONSE_LINE_MAX} bytes")
    );
    assert!(line.len() <= RESPONSE_LINE_MAX);

    let fits = ControlReply::list(vec![vec!["x".repeat(FIELD_MAX)]; 100]);
    assert!(fits.render().starts_with("OK 100 "));
}

#[test]
fn device_add_and_remove_are_refused_at_the_grammar() {
    for line in [
        "device-add 5,virtio-blk,/etc/shadow",
        "device-add",
        "device-remove virtio-blk@5",
    ] {
        let err = ControlRequest::parse(line).expect_err(line);
        assert!(err.contains("not supported"), "{line}: {err}");
        assert!(err.contains("fixed at boot"), "{line}: {err}");
    }
}

#[test]
fn the_read_only_verbs_parse_and_take_no_argument() {
    assert_eq!(ControlRequest::parse("status"), Ok(ControlRequest::Status));
    assert_eq!(
        ControlRequest::parse("metrics"),
        Ok(ControlRequest::Metrics)
    );
    assert_eq!(ControlRequest::parse("halt"), Ok(ControlRequest::Halt));
    assert_eq!(
        ControlRequest::parse("shutdown"),
        Ok(ControlRequest::Shutdown)
    );
    for verb in ["status", "metrics", "halt", "shutdown"] {
        let err = ControlRequest::parse(&format!("{verb} now"))
            .expect_err("an argument is refused");
        assert_eq!(err, format!("{verb} takes no argument"));
    }
}

#[test]
fn a_poisoned_slot_still_takes_the_sink() {
    let slot = ControlSlot::default();
    let poisoner = slot.clone();
    thread::spawn(move || {
        let _guard = poisoner.sink.lock().expect("lock");
        panic!("poison the slot");
    })
    .join()
    .expect_err("the worker panics on purpose");

    slot.install(Arc::new(EchoSink));

    // A poisoned lock must not kill the VMM, and must not swallow
    // the sink either.
    let held = slot.sink.lock().unwrap_or_else(|e| e.into_inner());
    assert!(held.is_some());
}

#[test]
fn an_empty_slot_hands_back_no_sink() {
    let slot = ControlSlot::default();
    assert!(slot.sink().is_none());
    slot.install(Arc::new(EchoSink));
    assert!(slot.sink().is_some());
    // The clone shares the slot: the binary installs into a clone.
    assert!(slot.clone().sink().is_some());
}

/// Records the `snapshot` it was given.
#[derive(Default)]
struct SnapshotSink {
    taken: Mutex<Option<SnapshotThen>>,
}

impl ControlSink for SnapshotSink {
    fn handle(&self, request: ControlRequest) -> ControlReply {
        ControlReply::refused(format!("{request:?}"))
    }

    fn snapshot(
        &self,
        then: SnapshotThen,
        files: SnapshotFiles,
    ) -> ControlReply {
        let mut memory = files.memory;
        memory.write_all(b"m").expect("the memory file is writable");
        *self.taken.lock().expect("lock") = Some(then);
        ControlReply::record(["saved".to_string()])
    }
}

fn three_files() -> RequestFds {
    RequestFds::from_files(
        (0..SNAPSHOT_FILES)
            .map(|_| tempfile::tempfile().expect("tempfile"))
            .collect(),
    )
}

#[test]
fn the_lifecycle_verbs_parse_and_take_no_argument() {
    assert_eq!(ControlRequest::parse("pause"), Ok(ControlRequest::Pause));
    assert_eq!(ControlRequest::parse("resume"), Ok(ControlRequest::Resume));
    assert_eq!(
        ControlRequest::parse("release"),
        Ok(ControlRequest::Release)
    );
    for verb in ["pause", "resume", "release"] {
        let err = ControlRequest::parse(&format!("{verb} now"))
            .expect_err("no argument");
        assert!(err.contains("takes no argument"), "{err}");
    }
}

#[test]
fn snapshot_takes_hold_resume_or_exit() {
    let parse = ControlRequest::parse;
    assert_eq!(
        parse("snapshot"),
        Ok(ControlRequest::Snapshot(SnapshotThen::Hold))
    );
    assert_eq!(
        parse("snapshot hold"),
        Ok(ControlRequest::Snapshot(SnapshotThen::Hold))
    );
    assert_eq!(
        parse("snapshot resume"),
        Ok(ControlRequest::Snapshot(SnapshotThen::Resume))
    );
    assert_eq!(
        parse("snapshot exit"),
        Ok(ControlRequest::Snapshot(SnapshotThen::Exit))
    );
    assert!(parse("snapshot /etc/passwd").is_err());
    assert!(parse("snapshot hold now").is_err());
}

#[test]
fn snapshot_without_its_files_is_refused() {
    let sink = SnapshotSink::default();
    let answer = answer_line(&sink, "snapshot");
    assert!(
        answer.starts_with("ERR snapshot needs 3 open files"),
        "{answer}"
    );
    assert!(sink.taken.lock().expect("lock").is_none());
}

#[test]
fn snapshot_with_three_files_reaches_the_sink() {
    let sink = SnapshotSink::default();
    let answer = answer_request(&sink, "snapshot resume", three_files()).0;
    assert_eq!(answer, "OK saved");
    assert_eq!(
        *sink.taken.lock().expect("lock"),
        Some(SnapshotThen::Resume)
    );
}

#[test]
fn a_verb_that_takes_no_files_refuses_them() {
    let sink = SnapshotSink::default();
    let answer = answer_request(&sink, "status", three_files()).0;
    assert_eq!(answer, "ERR this request takes no descriptors");
}

#[test]
fn a_default_sink_refuses_snapshot() {
    let answer = answer_request(&EchoSink, "snapshot", three_files()).0;
    assert_eq!(answer, format!("ERR {NO_SNAPSHOT}"));
}

/// The whole path: the peer sends the line and the files in one
/// `sendmsg`, and the session hands both to the sink.
#[test]
fn a_session_passes_the_files_sent_with_the_line() {
    use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage};
    use std::mem::MaybeUninit;
    use std::os::fd::AsFd;

    let sink = Arc::new(SnapshotSink::default());
    let slot = installed(Arc::clone(&sink) as Arc<dyn ControlSink>);
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));

    let files: Vec<File> = (0..SNAPSHOT_FILES)
        .map(|_| tempfile::tempfile().expect("tempfile"))
        .collect();
    let fds: Vec<_> = files.iter().map(|f| f.as_fd()).collect();
    let mut space =
        [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(SNAPSHOT_FILES))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    sendmsg(
        &client,
        &[io::IoSlice::new(b"snapshot hold\n")],
        &mut control,
        rustix::net::SendFlags::empty(),
    )
    .expect("sendmsg");

    assert_eq!(read_line_raw(&mut client), "OK saved");
    assert_eq!(*sink.taken.lock().expect("lock"), Some(SnapshotThen::Hold));
    let mut written = Vec::new();
    let mut memory = &files[0];
    io::Seek::rewind(&mut memory).expect("rewind");
    memory.read_to_end(&mut written).expect("read");
    assert_eq!(written, b"m");

    drop(client);
    handle.join().expect("session thread");
}

/// Answers `screenshot` with a body, and names any other request.
struct ShotSink;

impl ControlSink for ShotSink {
    fn handle(&self, request: ControlRequest) -> ControlReply {
        match request {
            ControlRequest::Desktop(DesktopRequest::Screenshot) => {
                ControlReply::with_body(
                    ["png".to_string(), "2".to_string(), "1".to_string()],
                    b"\x89PNG\nbody".to_vec(),
                )
            }
            other => ControlReply::refused(format!("{other:?}")),
        }
    }
}

#[test]
fn the_desktop_verbs_reach_the_sink_parsed() {
    assert_eq!(
        ControlRequest::parse("pointer 3 4 1"),
        Ok(ControlRequest::Desktop(DesktopRequest::Pointer {
            x: 3,
            y: 4,
            buttons: 1
        }))
    );
    assert!(ControlRequest::parse("key 30").is_err());
    let line = answer_line(&ShotSink, "scroll 2");
    assert!(line.contains("Scroll(2)"), "{line}");
}

/// The line gives the body's length and the body follows it whole,
/// with no newline of its own; the next answer is a line again.
#[test]
fn a_body_follows_its_line_on_the_wire() {
    let slot = installed(Arc::new(ShotSink));
    let (mut client, handle) = session(&slot, Arc::new(AtomicBool::new(false)));
    client.write_all(b"screenshot\nstatus\n").expect("send");
    assert_eq!(read_line_raw(&mut client), "OK png,2,1,9");
    let mut body = [0u8; 9];
    client.read_exact(&mut body).expect("body");
    assert_eq!(&body, b"\x89PNG\nbody");
    assert!(read_line_raw(&mut client).starts_with("ERR "));
    drop(client);
    handle.join().expect("session thread");
}

#[test]
fn a_body_past_the_cap_is_a_refusal_with_no_body() {
    let reply = ControlReply::with_body([], vec![0; RESPONSE_BODY_MAX + 1]);
    assert!(matches!(reply, ControlReply::Refused(_)));
    struct Big;
    impl ControlSink for Big {
        fn handle(&self, _request: ControlRequest) -> ControlReply {
            ControlReply::with_body([], vec![0; RESPONSE_BODY_MAX + 1])
        }
    }
    let (line, body) = answer(&Big, "screenshot");
    assert!(line.starts_with("ERR "), "{line}");
    assert!(body.is_none());
}

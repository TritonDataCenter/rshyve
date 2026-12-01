// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Descriptors a host peer sends with a request (`SCM_RIGHTS`).
//!
//! After the privilege lock the VMM cannot open a host path for
//! writing, so a verb that writes host files is given them open. The
//! peer sends the request line in one `sendmsg` with the descriptors
//! attached; they arrive with the first byte read.

use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use rustix::net::{
    recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
};

/// The most descriptors one request may carry: `snapshot` takes three.
pub const REQUEST_FDS_MAX: usize = 3;

/// The descriptors that came with one request line.
#[derive(Default)]
pub struct RequestFds {
    fds: Vec<OwnedFd>,
    /// More arrived than [`REQUEST_FDS_MAX`], or the kernel cut the
    /// control message. The extras are closed and the request refused.
    overflow: bool,
}

impl RequestFds {
    pub fn len(&self) -> usize {
        self.fds.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fds.is_empty() && !self.overflow
    }

    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    /// The descriptors as files, in the order the peer sent them.
    pub fn into_files(self) -> Vec<File> {
        self.fds.into_iter().map(File::from).collect()
    }

    #[cfg(test)]
    pub(super) fn from_files(files: Vec<File>) -> Self {
        Self {
            fds: files.into_iter().map(OwnedFd::from).collect(),
            overflow: false,
        }
    }

    fn keep(&mut self, fd: OwnedFd) {
        if self.fds.len() < REQUEST_FDS_MAX {
            self.fds.push(fd);
        } else {
            self.overflow = true;
        }
    }
}

/// Read one byte into `byte`, keeping the descriptors that came with
/// it. Returns the bytes read, 0 at end of stream.
pub(super) fn recv_byte(
    stream: &UnixStream,
    byte: &mut [u8; 1],
    fds: &mut RequestFds,
) -> io::Result<usize> {
    let mut space = [MaybeUninit::uninit();
        rustix::cmsg_space!(ScmRights(REQUEST_FDS_MAX))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut iov = [io::IoSliceMut::new(byte)];
    let got = recvmsg(stream, &mut iov, &mut control, RecvFlags::empty())?;
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(received) = message {
            for fd in received {
                fds.keep(fd);
            }
        }
    }
    if got.flags.contains(ReturnFlags::CTRUNC) {
        fds.overflow = true;
    }
    Ok(got.bytes)
}

#[cfg(test)]
mod tests {
    use std::io::{IoSlice, Read, Seek, Write};

    use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage};
    use std::os::fd::AsFd;

    use super::*;

    fn send_with(stream: &UnixStream, data: &[u8], files: &[&File]) {
        let fds: Vec<_> = files.iter().map(|f| f.as_fd()).collect();
        let mut space = vec![
            MaybeUninit::uninit();
            rustix::cmsg_space!(ScmRights(files.len().max(1)))
        ];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() {
            assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
        }
        sendmsg(
            stream,
            &[IoSlice::new(data)],
            &mut control,
            rustix::net::SendFlags::empty(),
        )
        .expect("sendmsg");
    }

    fn read_all(
        stream: &UnixStream,
        n: usize,
        fds: &mut RequestFds,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..n {
            let mut byte = [0u8; 1];
            assert_eq!(recv_byte(stream, &mut byte, fds).expect("recv"), 1);
            out.push(byte[0]);
        }
        out
    }

    #[test]
    fn descriptors_arrive_with_the_line_they_were_sent_with() {
        let (a, b) = UnixStream::pair().expect("pair");
        let mut file = tempfile::tempfile().expect("tempfile");
        send_with(&a, b"snapshot\n", &[&file]);

        let mut fds = RequestFds::default();
        assert_eq!(read_all(&b, 9, &mut fds), b"snapshot\n");
        assert_eq!(fds.len(), 1);
        assert!(!fds.overflowed());

        // The descriptor is the file the peer opened.
        let mut theirs = fds.into_files().remove(0);
        theirs.write_all(b"saved").expect("write");
        let mut back = String::new();
        file.rewind().expect("rewind");
        file.read_to_string(&mut back).expect("read");
        assert_eq!(back, "saved");
    }

    #[test]
    fn descriptors_past_the_cap_are_closed_and_flagged() {
        let (a, b) = UnixStream::pair().expect("pair");
        let files: Vec<File> = (0..REQUEST_FDS_MAX + 1)
            .map(|_| tempfile::tempfile().expect("tempfile"))
            .collect();
        let refs: Vec<&File> = files.iter().collect();
        send_with(&a, b"x\n", &refs);

        let mut fds = RequestFds::default();
        read_all(&b, 2, &mut fds);
        assert!(fds.overflowed());
        assert!(fds.len() <= REQUEST_FDS_MAX);
    }

    #[test]
    fn a_plain_line_carries_no_descriptors() {
        let (mut a, b) = UnixStream::pair().expect("pair");
        a.write_all(b"status\n").expect("write");
        let mut fds = RequestFds::default();
        assert_eq!(read_all(&b, 7, &mut fds), b"status\n");
        assert!(fds.is_empty());
    }
}

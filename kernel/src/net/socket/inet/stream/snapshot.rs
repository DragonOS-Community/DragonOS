use super::{info::TcpState, inner::Inner, TcpSocket};
use crate::filesystem::vfs::InodeId;
use core::sync::atomic::Ordering;
use smoltcp::wire::{IpEndpoint, IpVersion};

/// Scalar state of a registered TCP owner. No stack lock escapes the read.
pub(crate) struct TcpRow {
    pub local: IpEndpoint,
    pub peer: Option<IpEndpoint>,
    pub state: u8,
    pub tx: usize,
    pub rx: usize,
    pub uid: usize,
    pub inode: InodeId,
}

impl TcpSocket {
    pub(crate) fn snapshot_row(&self, version: IpVersion) -> Option<TcpRow> {
        if self.ip_version != version {
            return None;
        }
        let (local, peer, state, tx, rx) = {
            // Match the send and flush lock order so a transfer into the
            // transport queue cannot hide or double-count accepted bytes.
            let cork = self.cork_buf.lock();
            let guard = self.inner.read();
            // A registry pin can outlive the last descriptor. Deferred close
            // keeps transport state alive without retaining the inode binding.
            if self.open_files.load(Ordering::Acquire) == 0 {
                return None;
            }
            let inner = guard.as_ref()?;
            match inner {
                Inner::Listening(listener) => (
                    listener.get_name(),
                    None,
                    TcpState::Listen,
                    0,
                    listener.accept_queue_len(),
                ),
                Inner::Connecting(_) | Inner::Established(_) => inner.with_socket(|s| {
                    let state = TcpState::from(s.state());
                    // Linux detaches TIME_WAIT from the descriptor owner
                    // even if the application kept the half-closed file.
                    if matches!(state, TcpState::Close | TcpState::TimeWait) {
                        return None;
                    }
                    // Shutdown can queue FIN behind corked data before the
                    // transport enters FIN-WAIT-1 or LAST-ACK.
                    let deferred = matches!(state, TcpState::Established | TcpState::CloseWait)
                        && self.send_fin_deferred.load(Ordering::Relaxed);
                    Some((
                        s.local_endpoint()?,
                        Some(s.remote_endpoint()?),
                        state,
                        s.send_queue_seq_len() + cork.pending_len() + usize::from(deferred),
                        s.recv_queue_seq_len(),
                    ))
                })??,
                Inner::Init(_) | Inner::Closed(_) => return None,
            }
        };
        Some(TcpRow {
            local,
            peer,
            state: state as u8,
            tx,
            rx,
            uid: self.inode_metadata.snapshot(self.inode_id).uid,
            inode: self.inode_id,
        })
    }
}

//! Loopback ports for sandboxes: the kernel picks a free port, and the
//! daemon keeps it reserved until the sandbox ends, so two sandboxes started
//! at the same time never get the same port.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Default)]
pub struct PortAllocator {
    reserved: Arc<Mutex<HashSet<u16>>>,
}

/// A reserved port, released when dropped.
#[derive(Debug)]
pub struct PortLease {
    port: u16,
    reserved: Arc<Mutex<HashSet<u16>>>,
}

impl PortLease {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for PortLease {
    fn drop(&mut self) {
        self.reserved
            .lock()
            .expect("port reservations lock")
            .remove(&self.port);
    }
}

impl PortAllocator {
    pub fn new() -> Self {
        PortAllocator::default()
    }

    /// A port that is free on `host` now and not reserved by another sandbox.
    pub fn reserve(&self, host: IpAddr) -> io::Result<PortLease> {
        for _ in 0..64 {
            let port = TcpListener::bind(SocketAddr::new(host, 0))?
                .local_addr()?
                .port();
            let mut reserved = self.reserved.lock().expect("port reservations lock");
            if reserved.insert(port) {
                return Ok(PortLease {
                    port,
                    reserved: Arc::clone(&self.reserved),
                });
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("no free port on {host} after 64 attempts"),
        ))
    }

    pub fn reserved(&self) -> usize {
        self.reserved.lock().expect("port reservations lock").len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Harm if it fails: two sandboxes started together bind the same port
    /// and one of their services fails to start.
    #[test]
    fn reserved_ports_are_never_handed_out_twice_until_released() {
        let allocator = PortAllocator::new();
        let host = IpAddr::from([127, 0, 0, 1]);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let allocator = allocator.clone();
                std::thread::spawn(move || {
                    (0..16)
                        .map(|_| allocator.reserve(host).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let leases: Vec<PortLease> = threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        let unique: HashSet<u16> = leases.iter().map(PortLease::port).collect();
        assert_eq!(unique.len(), leases.len());
        assert_eq!(allocator.reserved(), 128);
        drop(leases);
        assert_eq!(allocator.reserved(), 0);
    }
}

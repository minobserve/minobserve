// Copyright 2026 OpenObserve Inc.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! Accepts connections, and ends those of clients that take too long.

use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    net::IpAddr,
    os::fd::{AsRawFd, RawFd},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{Extension, Router};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

use crate::{config::Config, logins::network};

/// For the whole head of a request, also of the next one on the same connection.
const HEAD_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a client can take nothing of a reply.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// Files that the server needs for itself.
const OWN_FILES: u64 = 128;
/// How often the log says that there are too many connections.
const NOTICE_INTERVAL: Duration = Duration::from_secs(60);

/// The address of the client, or of a proxy in front of the server.
#[derive(Clone, Copy)]
pub struct Peer(pub IpAddr);

/// Allows as many open files as this process can have, and returns their number.
fn max_files() -> io::Result<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a struct of this function
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let before = limit.rlim_cur;
    limit.rlim_cur = limit.rlim_max;
    // SAFETY: as above
    match unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } {
        0 => Ok(limit.rlim_cur),
        _ => Ok(before),
    }
}

fn limit_reply(socket: RawFd) {
    let time = REPLY_TIMEOUT.as_millis() as libc::c_uint;
    // SAFETY: the pointer and size belong to the number
    unsafe {
        libc::setsockopt(
            socket,
            libc::IPPROTO_TCP,
            libc::TCP_USER_TIMEOUT,
            (&raw const time).cast(),
            size_of_val(&time) as libc::socklen_t,
        );
    }
}

/// How many connections each address has.
#[derive(Clone, Default)]
struct Counts(Arc<Mutex<HashMap<IpAddr, usize>>>);

struct Place {
    counts: Counts,
    address: IpAddr,
}

impl Counts {
    fn add(&self, address: IpAddr, max: usize) -> Option<Place> {
        let address = network(address);
        let mut counts = self.0.lock().unwrap();
        let count = counts.entry(address).or_default();
        if *count >= max {
            return None;
        }
        *count += 1;
        Some(Place {
            counts: self.clone(),
            address,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut counts = self.counts.0.lock().unwrap();
        if let Entry::Occupied(mut count) = counts.entry(self.address) {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
    }
}

async fn accept(listener: &TcpListener) -> (TcpStream, IpAddr) {
    loop {
        match listener.accept().await {
            Ok((stream, address)) => return (stream, address.ip()),
            Err(error) => {
                eprintln!("A connection cannot be accepted: {error}");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// How many connections there can be.
#[derive(Clone, Copy)]
struct Limits {
    all: usize,
    /// From one address.
    each: usize,
}

impl Limits {
    fn new(files: u64, config: &Config) -> Self {
        let files = files.saturating_sub(OWN_FILES).max(1) as usize;
        let all = files.min(config.max_connections.get());
        // behind a proxy, they all come from its address
        let is_proxied = config.client_ip_header.is_some();
        let each = if is_proxied { all } else { all.div_ceil(2) };
        Self { all, each }
    }
}

/// Says so on stderr, but not for each connection.
#[derive(Default)]
struct Notice(Option<Instant>);

impl Notice {
    fn say(&mut self, text: impl FnOnce() -> String) {
        if self.0.is_none_or(|last| last.elapsed() > NOTICE_INTERVAL) {
            self.0 = Some(Instant::now());
            eprintln!("{}. MINOBSERVE_MAX_CONNECTIONS can change that", text());
        }
    }
}

/// Runs for as long as the server.
pub async fn serve(listener: TcpListener, router: Router, config: &Config) -> io::Result<()> {
    let limits = Limits::new(max_files()?, config);
    serve_with(listener, router, limits, HEAD_TIMEOUT).await
}

async fn serve_with(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    head_timeout: Duration,
) -> io::Result<()> {
    let free = Arc::new(Semaphore::new(limits.all));
    let counts = Counts::default();
    let (mut is_full, mut has_half) = (Notice::default(), Notice::default());
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new());
    http.header_read_timeout(head_timeout);
    loop {
        if free.available_permits() == 0 {
            is_full.say(|| format!("All {} connections are in use, and others wait", limits.all));
        }
        let permit = free.clone().acquire_owned().await;
        let permit = permit.map_err(io::Error::other)?;
        let (stream, address) = accept(&listener).await;
        // one address must not keep all others out
        let Some(place) = counts.add(address, limits.each) else {
            has_half.say(|| {
                let each = limits.each;
                format!("{address} has {each} connections, and cannot have more")
            });
            continue;
        };
        limit_reply(stream.as_raw_fd());
        let service = router.clone().layer(Extension(Peer(address)));
        let connection =
            http.serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
        tokio::spawn(async move {
            // an error only means that the client is gone or too slow
            let _ = connection.await;
            drop((permit, place));
        });
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::routing::get;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpSocket,
    };

    use super::*;

    const REQUEST: &str = "GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n";

    async fn ask(address: SocketAddr, from: &str) -> io::Result<String> {
        let socket = TcpSocket::new_v4()?;
        socket.bind(SocketAddr::new(from.parse().unwrap(), 0))?;
        let mut stream = socket.connect(address).await?;
        stream.write_all(REQUEST.as_bytes()).await?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await?;
        Ok(reply)
    }

    #[test]
    fn there_are_never_more_connections_than_set() {
        let mut config = Config::for_test(std::path::Path::new(""));
        let limits = |config: &Config, files| {
            let Limits { all, each } = Limits::new(files, config);
            (all, each)
        };
        assert_eq!(limits(&config, 1 << 20), (1024, 512));
        assert_eq!(limits(&config, OWN_FILES + 10), (10, 5));
        assert_eq!(limits(&config, 10), (1, 1));
        for (max, each) in [(1, 1), (3, 2), (8, 4)] {
            config.max_connections = max.try_into().unwrap();
            assert_eq!(limits(&config, 1 << 20), (max, each));
        }
        config.client_ip_header = Some(axum::http::HeaderName::from_static("x-real-ip"));
        assert_eq!(limits(&config, 1 << 20), (8, 8));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_clients_do_not_keep_others_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/",
            get(async |Extension(Peer(peer)): Extension<Peer>| peer.to_string()),
        );
        tokio::spawn(serve_with(
            listener,
            router,
            Limits { all: 6, each: 3 },
            Duration::from_secs(2),
        ));
        let mut slow = vec![];
        // the last one waits after its request
        for start in [
            "",
            "GET / HTTP/1.1\r\n",
            "GET / HTTP/1.1\r\nHost: a\r\n\r\n",
        ] {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(start.as_bytes()).await.unwrap();
            slow.push(stream);
        }
        let is_ok = |reply: io::Result<String>| reply.is_ok_and(|r| r.starts_with("HTTP/1.1 200"));
        assert!(!is_ok(ask(address, "127.0.0.1").await));
        let reply = ask(address, "127.0.0.2").await.unwrap();
        assert!(reply.ends_with("127.0.0.2"));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(is_ok(ask(address, "127.0.0.1").await));
    }
}

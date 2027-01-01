//! Sends the log files and Prometheus metrics of a machine to a server. All of it first goes to a
//! queue on the disk, and leaves the queue once the server has said that it is on its disk.

mod buffer;
mod config;
mod delivery;
mod files;
mod http;
mod journal;
mod metrics;
mod open;
mod records;
mod system;

use std::{
    collections::VecDeque,
    env,
    error::Error,
    fs::File,
    panic, process, thread,
    time::{Duration, Instant},
};

use buffer::{Buffer, Header, Kind};
use config::{Config, host, public_url};
use delivery::{Delivery, Refused};
use files::Collector;
use http::Client;
use metrics::Requests;
use minobserve_core::{help::answer, private::create_private_dir};
use system::System;

const MIN_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(30);
/// How many bytes of metrics stay in the memory while the buffer is full.
const MAX_WAITING: usize = 4 << 20;

/// Reports a problem that lasts once in a while only.
#[derive(Default)]
struct Reporter {
    last: Option<Instant>,
}

impl Reporter {
    fn report(&mut self, message: &str) {
        if self
            .last
            .is_none_or(|last| last.elapsed() > Duration::from_secs(60))
        {
            eprintln!("{message}");
            self.last = Some(Instant::now());
        }
    }

    fn resolve(&mut self, message: &str) {
        if self.last.take().is_some() {
            eprintln!("{message}");
        }
    }
}

/// Agents that lose the server together must not return together.
fn random(duration: Duration) -> Duration {
    let mut byte = [0];
    // SAFETY: the pointer and length belong to the array
    unsafe { libc::getrandom(byte.as_mut_ptr().cast(), 1, 0) };
    duration.mul_f64(0.5 + f64::from(byte[0]) / 510.0)
}

fn collect_logs(config: &Config, buffer: &Buffer) {
    let labels = config.labels.clone();
    let mut collector = Collector::new(config.logs.clone(), labels, buffer.positions());
    let mut reporter = Reporter::default();
    loop {
        match collector.collect(buffer) {
            Ok(()) => reporter.resolve("Log files are read again"),
            Err(error) => reporter.report(&format!("Log files have to wait: {error}")),
        }
        thread::sleep(config.interval);
    }
}

fn collect_metrics(config: &Config, buffer: &Buffer, client: &Client) {
    let mut waiting: VecDeque<Vec<u8>> = VecDeque::new();
    let mut reporter = Reporter::default();
    let mut next = Instant::now();
    let system = config.system.clone().map(System::new);
    loop {
        let mut requests = Requests::default();
        if let Some(system) = &system {
            let (text, errors) = system.scrape();
            errors.iter().for_each(|error| eprintln!("{error}"));
            let mut labels = config.labels.clone();
            // without it, the metrics of two machines could be the same series
            let instance = labels.entry("instance".into());
            instance.or_insert_with(|| system.name().unwrap_or_default());
            requests.add(Some(&text), &labels, records::now() / 1000);
        }
        for url in &config.scrape {
            let mut labels = config.labels.clone();
            labels.insert("instance".into(), host(url));
            let reply = client.scrape(url);
            if let Err(error) = &reply {
                eprintln!("{}: {error}", public_url(url));
            }
            let time = records::now() / 1000;
            let failed = requests.add(reply.ok().as_deref(), &labels, time);
            if failed > 0 {
                eprintln!("{}: {failed} lines cannot be read", public_url(url));
            }
        }
        waiting.extend(requests.bodies());
        while let Some(body) = waiting.front() {
            let header = Header {
                kind: Kind::Metrics,
                positions: vec![],
                cursor: None,
            };
            if let Err(error) = buffer.add(header, body) {
                reporter.report(&format!("Metrics have to wait in the memory: {error}"));
                break;
            }
            waiting.pop_front();
        }
        while waiting.iter().map(Vec::len).sum::<usize>() > MAX_WAITING {
            waiting.pop_front();
            eprintln!("Metrics are lost, since the disk has been full for too long");
        }
        next += config.scrape_interval;
        let now = Instant::now();
        next = next.max(now);
        thread::sleep(next - now);
    }
}

/// Sends one batch after the other. Each is sent until the server has it, or has refused it.
fn send(buffer: &Buffer, delivery: &Delivery) {
    let mut reporter = Reporter::default();
    let mut retry = MIN_RETRY;
    loop {
        let result = buffer.next().map_err(|e| e.to_string()).and_then(|item| {
            let mut result = Ok(());
            let receipt = item.deliver(|payload| {
                result = delivery.send(payload);
                result.is_ok()
            });
            receipt
                .into_iter()
                .for_each(|receipt| buffer.confirm(receipt));
            result
        });
        match result {
            Ok(()) => {
                reporter.resolve("The server takes records again");
                retry = MIN_RETRY;
            }
            Err(error) => {
                reporter.report(&format!(
                    "Records cannot be sent, which is tried again: {error}"
                ));
                thread::sleep(random(retry));
                retry = (retry * 2).min(MAX_RETRY);
            }
        }
    }
}

/// The agent keeps each log file open, so that it can read the rest of one that is deleted.
fn allow_open_files() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointers are to a struct of this function
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

extern "C" fn stop(_: libc::c_int) {
    // SAFETY: allowed in signal handlers. What is not on the disk yet is read again.
    unsafe { libc::_exit(0) }
}

fn main() -> Result<(), Box<dyn Error>> {
    if let Some(text) = answer(
        env::args().skip(1),
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        include_str!("../README.md"),
    )? {
        println!("{text}");
        return Ok(());
    }
    // The first process of a container gets no default action for signals.
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only ends the process
        unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) };
    }
    let config = Config::from_env()?;
    create_private_dir(&config.data_dir)?;
    let lock = File::create(config.data_dir.join("lock"))?;
    lock.try_lock()
        .map_err(|e| format!("Another agent uses this directory: {e}"))?;
    let buffer = Buffer::open(config.data_dir.join("queue"), config.max_disk)?;
    let client = Client::new(&config)?;
    let refused = Refused::new(config.data_dir.join("refused"), config.max_disk / 16);
    let delivery = Delivery::new(&client, &refused);
    println!("Sending to {}", public_url(&config.url));
    allow_open_files();
    // a panic must not leave the agent half alive
    panic::set_hook(Box::new(|info| {
        eprintln!("{info}");
        process::abort();
    }));
    thread::scope(|scope| {
        scope.spawn(|| send(&buffer, &delivery));
        if !config.logs.is_empty() {
            scope.spawn(|| collect_logs(&config, &buffer));
        }
        if let Some(root) = &config.journal {
            scope.spawn(|| journal::collect(root, &config, &buffer));
        }
        if !config.scrape.is_empty() || config.system.is_some() {
            scope.spawn(|| collect_metrics(&config, &buffer, &client));
        }
    });
    Ok(())
}

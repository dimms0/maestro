use std::process::Command;
use std::time::{Duration, Instant};

use crate::ring::Consumer;
use crate::shm::{self, Section};
use crate::{log_error, logging};

pub const WORKER_ARG: &str = "--worker";

const RESTART_DELAY: Duration = Duration::from_secs(2);
const MAX_CRASHES: usize = 5;
const CRASH_WINDOW: Duration = Duration::from_secs(60);

pub fn run() {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => return log_error!("Failed to find maestrod: {err}"),
    };
    let mut crashes: Vec<Instant> = Vec::new();

    loop {
        let mut worker = match Command::new(&exe).arg(WORKER_ARG).spawn() {
            Ok(worker) => worker,
            Err(err) => return log_error!("Failed to start the Maestro service: {err}"),
        };
        let pid = worker.id();

        if worker.wait().is_ok_and(|status| status.success()) {
            return;
        }
        close_rings(pid);

        crashes.retain(|at| at.elapsed() < CRASH_WINDOW);
        crashes.push(Instant::now());
        if crashes.len() >= MAX_CRASHES {
            return log_error!("Maestro keeps crashing, so it was not restarted again");
        }
        logging::notify(
            "Maestro restarted",
            "The Maestro service stopped unexpectedly and was restarted.",
        );
        std::thread::sleep(RESTART_DELAY);
    }
}

fn close_rings(pid: u32) {
    // rings already retired leave gaps in the ids, so the scan stops
    // after 1024 missing in a row
    let mut missing = 0;
    for id in 0.. {
        match Section::open(&shm::ring_name(pid, id)) {
            Ok(section) => {
                missing = 0;
                Consumer::new(section).close();
            }
            Err(_) if missing == 1023 => break,
            Err(_) => missing += 1,
        }
    }
}

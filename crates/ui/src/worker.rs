//! Background worker: keeps the interface responsive while the client is being
//! driven.  One thread owns the platform objects and runs one job at a time.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use dyetrace_core::image::Rgb;
use dyetrace_engine::cycle::{self, Options, Scan};

use crate::preview::{Capture, Preview};

#[derive(Clone, Debug)]
pub enum Job {
    /// Run the whole cycle.
    Auto(Options),
}

#[derive(Debug)]
pub enum Msg {
    Status(String),
    Scanned(Box<Scan>),
    Finished,
}

pub struct Worker {
    jobs: Sender<Job>,
    messages: Receiver<Msg>,
    stop: Arc<AtomicBool>,
    pub busy: bool,
}

impl Worker {
    pub fn spawn(preview: &Preview) -> Self {
        let (job_tx, job_rx) = channel::<Job>();
        let (msg_tx, msg_rx) = channel::<Msg>();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let capture = preview.capture();

        std::thread::spawn(move || {
            while let Ok(job) = job_rx.recv() {
                run_job(job, &capture, &msg_tx, &thread_stop);
            }
        });

        Self {
            jobs: job_tx,
            messages: msg_rx,
            stop,
            busy: false,
        }
    }

    pub fn submit(&mut self, job: Job) {
        self.stop.store(false, Ordering::SeqCst);
        self.busy = true;
        let _ = self.jobs.send(job);
    }

    pub fn poll(&mut self) -> Vec<Msg> {
        let mut out = Vec::new();
        while let Ok(msg) = self.messages.try_recv() {
            if matches!(msg, Msg::Finished) {
                self.busy = false;
            }
            out.push(msg);
        }
        out
    }

    /// Stop flag handed to the engine so long jobs can bail out.
    pub fn stop_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.stop))
    }
}

fn run_job(job: Job, capture: &Capture, messages: &Sender<Msg>, stop: &Arc<AtomicBool>) {
    use dyetrace_platform_native::{NativeMouse, NativeWindow};

    let window = NativeWindow::mabinogi();
    let mouse = NativeMouse::new();

    let send = |msg: Msg| {
        let _ = messages.send(msg);
    };

    match job {
        Job::Auto(mut opts) => {
            opts.stop = Some(Arc::clone(stop));
            send(Msg::Status("Starting".to_string()));

            // Measure the offsets first, and show them: the run arms the picker
            // anyway, so this costs one pass and the window can mark the samples
            // while the cycle goes.
            match cycle::scan_once(&window, capture, &mouse, &opts) {
                Ok(scan) => send(Msg::Scanned(Box::new(scan))),
                Err(err) => send(Msg::Status(fail_text(err))),
            }

            let mut detail = String::new();
            let outcome = cycle::run(&window, capture, &mouse, &opts, |line| {
                detail = line.to_string();
            });
            send(Msg::Status(match outcome {
                cycle::Outcome::Matched {
                    x,
                    y,
                    count,
                    samples,
                    chosen_only,
                    clicked,
                    ..
                } => format!(
                    "{} ({x},{y}) - {} #{}",
                    if clicked { "Clicked" } else { "Would click" },
                    cycle::found_phrase(count, samples, chosen_only),
                    hex(opts.colour)
                ),
                cycle::Outcome::Exhausted { cycles } => {
                    if stop.load(Ordering::Relaxed) {
                        format!("Stopped after {cycles} cycle(s)")
                    } else {
                        format!("No match after {cycles} cycle(s)")
                    }
                }
                cycle::Outcome::NoClient => {
                    if detail.is_empty() {
                        "Client or gradient not found".to_string()
                    } else {
                        detail
                    }
                }
                cycle::Outcome::PointerLost { cycles } => {
                    format!("Pointer could not be placed in cycle {cycles}")
                }
            }));
        }
    }

    send(Msg::Finished);
}

fn fail_text(err: cycle::ScanFail) -> String {
    match err {
        cycle::ScanFail::NoClient => "No client window found".to_string(),
        cycle::ScanFail::NoGradient => "No palette - is the dye window open?".to_string(),
        cycle::ScanFail::Pointer => "The pointer could not be placed".to_string(),
        cycle::ScanFail::NoLegend => {
            "The client never drew its sample squares - reopen the dye window".to_string()
        }
        cycle::ScanFail::ButtonUnknown => {
            "Cannot read the dye button - leaving it alone".to_string()
        }
    }
}

pub fn hex(colour: Rgb) -> String {
    format!("{:02X}{:02X}{:02X}", colour.r, colour.g, colour.b)
}

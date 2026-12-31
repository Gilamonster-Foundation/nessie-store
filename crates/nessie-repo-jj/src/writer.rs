//! The writer thread: the one place a volume's `jj-lib` state lives.

use crate::JjConfig;
use crate::volume::Volume;
use nessie_repo::RepoError;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

/// One request: a step to run against the volume. It carries its own reply
/// channel, so the thread needs to know nothing about what it runs.
type Job = Box<dyn FnOnce(&mut Volume) + Send>;

/// The handle the calling threads share.
pub(crate) struct Writer {
    /// `None` only while dropping.
    jobs: Option<Sender<Job>>,
    thread: Option<JoinHandle<()>>,
}

fn stopped() -> RepoError {
    RepoError::Backend("the volume's writer thread has stopped".to_owned())
}

impl Writer {
    /// Start the thread and create or open the volume on it. Returns once the
    /// volume is ready, or with the reason it is not.
    pub(crate) fn start(dir: PathBuf, config: JjConfig, create: bool) -> Result<Self, RepoError> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (ready, started) = mpsc::channel();
        let run = move || {
            let opened = pollster::block_on(async {
                if create {
                    Volume::init(dir, config).await
                } else {
                    Volume::open(dir, config).await
                }
            });
            let mut volume = match opened {
                Ok(volume) => volume,
                Err(err) => return drop(ready.send(Err(err))),
            };
            drop(ready.send(Ok(())));
            // Requests run in arrival order. The loop ends when the handle,
            // and with it the only sender, is dropped.
            for job in queue {
                job(&mut volume);
            }
        };
        let thread = thread::Builder::new()
            .name("nessie-repo-jj".to_owned())
            .spawn(run)
            .map_err(|err| RepoError::Backend(format!("starting the writer thread: {err}")))?;
        let writer = Self {
            jobs: Some(jobs),
            thread: Some(thread),
        };
        started.recv().map_err(|_| stopped())??;
        Ok(writer)
    }

    /// Run `job` on the writer thread and wait for its result.
    pub(crate) fn call<T, F>(&self, job: F) -> Result<T, RepoError>
    where
        T: Send + 'static,
        F: AsyncFnOnce(&mut Volume) -> Result<T, RepoError> + Send + 'static,
    {
        let (reply, result) = mpsc::channel();
        let job: Job = Box::new(move |volume| {
            // The caller may have gone away. Its request still ran in full.
            drop(reply.send(pollster::block_on(job(volume))));
        });
        self.jobs
            .as_ref()
            .ok_or_else(stopped)?
            .send(job)
            .map_err(|_| stopped())?;
        result.recv().map_err(|_| stopped())?
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Closing the channel ends the thread's loop after the queued requests.
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            // A panic on the writer thread was already reported to whoever was
            // waiting on it, as a stopped writer. There is nothing to add here.
            drop(thread.join());
        }
    }
}

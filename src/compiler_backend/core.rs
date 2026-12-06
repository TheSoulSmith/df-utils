use std::{
    sync::Arc,
    thread::{self, JoinHandle},
};

use crossbeam_queue::SegQueue;

use crate::{low::raw::Header, medium::flow_graph::FlowGraph};

use super::internals::{GlobalInternals, PlotSize};

/// A compilation session and the handle used to queue work and collect output.
///
/// `CompilerHandle` owns one worker thread per available CPU core. Call
/// [`submit`](Self::submit) to add compilation tasks, then [`complete`](Self::complete)
/// once to stop the workers and assemble the generated code.
pub struct CompilerHandle {
    // Kept for joining workers after compilation has been marked complete.
    thread_handles: Vec<JoinHandle<()>>,
    // Shared queues and synchronization state used by every worker thread.
    internals: Arc<GlobalInternals>,
}

impl CompilerHandle {
    /// Starts a compilation session with one worker per available CPU core.
    ///
    /// CPU affinity is set for each worker when possible. Returning an empty
    /// core list or failing to query the system core IDs is treated as an
    /// unrecoverable setup error.
    pub fn new(plot_size: PlotSize) -> Self {
        let core_ids = match core_affinity::get_core_ids() {
            Some(t) if t.len() > 0 => t,
            _ => panic!("Could not retrieve core IDs"),
        };
        let internals = Arc::new(GlobalInternals::new(core_ids.len(), plot_size));
        let mut thread_handles = Vec::with_capacity(core_ids.len());
        for core_id in core_ids {
            let t_internals = internals.clone();
            let handle = thread::spawn(move || {
                let _ = core_affinity::set_for_current(core_id);
                t_internals.run();
            });
            thread_handles.push(handle);
        }

        Self {
            thread_handles,
            internals,
        }
    }

    /// Queues a closure that can enqueue chunks or nested compilation tasks.
    ///
    /// The closure runs on a compiler worker and may be submitted in addition
    /// to, or while processing, another task.
    pub fn submit<F: FnOnce(&GlobalInternals) + Send + 'static>(&self, command: F) {
        self.internals.submit(command);
    }

    /// Stops worker processing and returns the assembled template strings.
    ///
    /// This method waits for all workers to exit. It returns [`Err`] when any
    /// compilation chunk reported an error or if the shared state is still
    /// referenced, which should only be possible while a submitted closure is
    /// still running.
    ///
    /// If it returns an error, it will have logged whatever caused it.
    ///
    /// This consumes the handle and must be called only after all work has
    /// been submitted.
    pub fn complete(self) -> Result<StitcherHandle, ()> {
        self.internals.mark_to_finish();
        self.internals.wait();
        for handle in self.thread_handles {
            handle.join().unwrap();
        }
        if self.internals.errored() {
            Err(())
        } else {
            match Arc::try_unwrap(self.internals) {
                Ok(t) => t.complete(),
                Err(_) => Err(()),
            }
        }
    }
}

pub struct StitcherHandle {
    internals: Arc<StitcherInternals>,
    thread_handles: Vec<JoinHandle<()>>,
}

impl StitcherHandle {
    pub(super) fn new(queue: SegQueue<(Header, usize)>, flow_graph: FlowGraph) -> Self {
        let core_ids = match core_affinity::get_core_ids() {
            Some(t) if t.len() > 0 => t,
            _ => panic!("Could not retrieve core IDs"),
        };
        let internals = Arc::new(StitcherInternals {
            queue,
            flow_graph,
            output: SegQueue::new(),
        });
        let mut thread_handles = Vec::with_capacity(core_ids.len());
        for core_id in core_ids {
            let t_internals = internals.clone();
            let handle = thread::spawn(move || {
                let _ = core_affinity::set_for_current(core_id);
                loop {
                    match t_internals.queue.pop() {
                        Some((header, node_id)) => t_internals
                            .output
                            .push(t_internals.flow_graph.stitch(header, node_id)),
                        None => break,
                    }
                }
            });
            thread_handles.push(handle);
        }

        Self {
            thread_handles,
            internals,
        }
    }

    pub fn complete(self) -> Result<Vec<String>, Vec<String>> {
        for handle in self.thread_handles {
            handle.join().unwrap();
        }
        match Arc::try_unwrap(self.internals) {
            Ok(internals) => {
                let out: Vec<Result<String, String>> = internals.output.into_iter().collect();
                if out.clone().into_iter().any(|r| r.is_err()) {
                    Err(out
                        .into_iter()
                        .filter(|r| r.is_err())
                        .map(|r| r.unwrap_err())
                        .collect())
                } else {
                    Ok(out.into_iter().map(|r| r.unwrap()).collect())
                }
            }
            Err(_) => Err(Vec::new()),
        }
    }
}

struct StitcherInternals {
    queue: SegQueue<(Header, usize)>,
    flow_graph: FlowGraph,
    output: SegQueue<Result<String, String>>,
}

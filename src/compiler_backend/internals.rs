//! Shared and line-local state used by the parallel compiler backend.

use std::{
    collections::BTreeMap,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

use crossbeam_queue::SegQueue;
use serde_json::Value;

use crate::low::raw::{
    Block, CallFunc, Chunk, FunctionParameter, Header, ParameterType, ScriptError, compile,
};

/// State shared by operations that compile the same source line.
///
/// A line-local mangler generates stable temporary variable names for
/// intermediate values. It is cloned when a compiler operation forks while
/// processing an expression.
#[derive(Clone)]
pub struct LineInternals {
    op_mangler: Mangler,
}

/// Shared state for all compiler workers in a compilation session.
///
/// Workers consume compilation chunks and nested tasks from lock-free queues,
/// record worker exit and error state, and finish by assembling successful
/// chunks in their original identifier order.
pub struct GlobalInternals {
    // Allocates monotonic chunk identifiers shared by every worker.
    chunk_mangler: AtomicMangler,
    func_name_mangler: AtomicMangler,
    // Raw chunks waiting to be validated and compiled.
    chunk_queue: SegQueue<(Chunk, String)>,
    // Compiled JSON chunks and their original identifiers.
    finished_chunk_queue: SegQueue<(Vec<Value>, usize)>,
    // User closures that may enqueue more work.
    tasks: SegQueue<Box<dyn FnOnce(&GlobalInternals) -> () + Send>>,
    // Set after submission ends so workers can exit once queues are empty.
    should_finish: AtomicBool,
    // Set for recoverable compilation errors and checked by the public handle.
    errored: AtomicBool,
    // Tasks or chunks currently claimed from a queue.
    active_tasks: AtomicUsize,
    // Number of workers still running, guarded with the completion condition.
    worker_completion: (Mutex<usize>, Condvar),
    // Requests to assemble compiled chunks under a template header.
    stitch: SegQueue<(Header, Vec<usize>)>,
}

/// A description of how compiled chunks should be assembled into a template.
///
/// The header describes the template metadata and `chunk_ids` identifies the
/// compiled chunks in output order.
pub struct Stitcher {
    header: Header,
    chunks: Vec<StitcherChunkEntry>,
    full_len: usize,
}

struct StitcherChunkEntry {
    id: usize,
    len: usize,
    // No scope because this only needs to store line variables.
    io: BTreeMap<String, ParameterType>,
}

impl StitcherChunkEntry {
    fn sub(&self, internals: &GlobalInternals) -> Result<usize, ScriptError> {
        let fn_name = internals.func_name_mangler.name();
        let parameters: Vec<FunctionParameter> = self
            .io
            .iter()
            .map(|(name, ty)| FunctionParameter::new(name, *ty))
            .collect();
        let header = Header::function_with_parameters(fn_name.clone(), true, parameters.clone())?;
        internals.stitch.push((header, vec![self.id]));
        let mut chunk = Chunk::new(internals);
        chunk.push(Block::action(CallFunc::Dynamic {
            name: fn_name,
            params: parameters.iter().map(|i| i.clone().into()).collect(),
            tags: (),
        })?);
        internals
            .chunk_queue
            .push((chunk.clone(), "Line-shortening chunk proxy".to_string()));
        Ok(chunk.id())
    }
}

impl<'a> From<&'a Chunk> for StitcherChunkEntry {
    fn from(value: &'a Chunk) -> Self {
        Self {
            id: value.id(),
            len: value.block_count(),
            io: value.io.clone(),
        }
    }
}

#[derive(Clone)]
struct Mangler {
    id: usize,
}

impl Mangler {
    fn new() -> Self {
        Self { id: 0 }
    }
    fn id(&mut self) -> usize {
        self.id += 1;
        self.id - 1
    }
}

struct AtomicMangler {
    id: AtomicUsize,
}

struct WorkerGuard<'a> {
    internals: &'a GlobalInternals,
}

impl Drop for WorkerGuard<'_> {
    fn drop(&mut self) {
        let (lock, completion) = &self.internals.worker_completion;
        let mut worker_count = lock.lock().unwrap();
        *worker_count -= 1;
        completion.notify_all();
    }
}

impl AtomicMangler {
    fn new() -> Self {
        Self {
            id: AtomicUsize::new(0),
        }
    }
    fn id(&self) -> usize {
        self.id.fetch_add(1, SeqCst)
    }
    fn name(&self) -> String {
        format!("df-utils-internals:{}", self.id.fetch_add(1, SeqCst))
    }
}

impl LineInternals {
    /// Creates a line-local state with no allocated temporary operations.
    pub fn new() -> Self {
        Self {
            op_mangler: Mangler::new(),
        }
    }
    /// Generates the next unique temporary operation variable name for this line.
    pub(crate) fn op_var(&mut self) -> String {
        format!("df-utils-internals-op:{}", self.op_mangler.id())
    }
}

impl GlobalInternals {
    /// Creates shared compiler state for a worker pool of `core_count` threads.
    pub(crate) fn new(core_count: usize) -> Self {
        Self {
            chunk_mangler: AtomicMangler::new(),
            func_name_mangler: AtomicMangler::new(),
            chunk_queue: SegQueue::new(),
            finished_chunk_queue: SegQueue::new(),
            tasks: SegQueue::new(),
            should_finish: AtomicBool::new(false),
            errored: AtomicBool::new(false),
            active_tasks: AtomicUsize::new(0),
            worker_completion: (Mutex::new(core_count), Condvar::new()),
            stitch: SegQueue::new(),
        }
    }
    pub(crate) fn chunk_id(&self) -> usize {
        self.chunk_mangler.id()
    }
    /// Marks the end of submission so workers may exit after the queues drain.
    ///
    /// This must be called only after all top-level tasks and chunks have been
    /// submitted.
    pub(crate) fn mark_to_finish(&self) {
        self.should_finish.store(true, SeqCst);
    }
    /// Processes chunks and nested tasks until shutdown is safe.
    pub(crate) fn run(&self) {
        let _worker = WorkerGuard { internals: self };
        loop {
            // Claiming work first keeps nested tasks and chunks visible to the
            // worker guard's in-flight accounting.
            self.active_tasks.fetch_add(1, SeqCst);

            // Chunks are prioritized because tasks commonly enqueue chunks.
            match self.chunk_queue.pop() {
                Some((chunk, note)) => {
                    match chunk.validate_compilable() {
                        Ok(_) => {
                            self.finished_chunk_queue
                                .push((chunk.compile(), chunk.id()));
                        }
                        Err(e) => {
                            self.errored.store(true, SeqCst);
                            eprintln!("{}\nat {}", e, note)
                        }
                    }
                    self.active_tasks.fetch_sub(1, SeqCst);
                    continue;
                }
                None => {}
            }
            match self.tasks.pop() {
                Some(task) => {
                    // The task may synchronously submit additional work.
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(self))) {
                        Ok(_) => {}
                        Err(_) => {
                            eprintln!("Task execution panicked");
                            self.error();
                        }
                    };
                    self.active_tasks.fetch_sub(1, SeqCst);
                }
                None => {
                    let remaining = self.active_tasks.fetch_sub(1, SeqCst) - 1;
                    // Exit only after every worker is idle and no work remains.
                    if remaining == 0
                        && self.should_finish.load(SeqCst)
                        && self.chunk_queue.is_empty()
                        && self.tasks.is_empty()
                    {
                        break;
                    }
                    std::thread::yield_now();
                }
            }
        }
    }
    /// Marks the compilation as having errored.
    ///
    /// This does not end the compilation or panic, which allows the compilation to record more errors, providing a better debugging experience.
    ///
    /// You should also use `eprintln!` to log the specifics of your error.
    pub fn error(&self) {
        self.errored.store(true, SeqCst);
    }

    /// Queues a closure for execution by a compiler worker.
    ///
    /// Closures may submit further tasks, allowing compilation to expand work
    /// dynamically while a session is running.
    pub fn submit<F: FnOnce(&GlobalInternals) + Send + 'static>(&self, command: F) {
        self.tasks
            .push(Box::new(command) as Box<dyn FnOnce(&GlobalInternals) + Send>);
    }

    pub(crate) fn errored(&self) -> bool {
        self.errored.load(SeqCst)
    }

    /// Sorts compiled chunks by identifier and stitches each requested output.
    ///
    /// Sorting makes assembly independent of lock-free queue completion order.
    pub(crate) fn complete(self) -> Result<Vec<String>, ()> {
        let mut chunks: Vec<(Vec<Value>, usize)> = self.finished_chunk_queue.into_iter().collect();
        chunks.sort_by_key(|c| c.1);
        let out = self.stitch.into_iter().map(|(header, chunk_ids)| {
            (
                header,
                chunk_ids
                    .iter()
                    .map(|id| chunks.binary_search_by_key(id, |chunk| chunk.1))
                    .map(|r| r.unwrap())
                    .collect::<Vec<_>>(),
            )
        });

        let mut err = false;

        let compiled = out
            .map(|(header, chunk_ids)| {
                match compile(
                    header.clone(),
                    chunk_ids.iter().map(|id| chunks[*id].0.clone()).collect(),
                ) {
                    Err(e) => {
                        err = true;
                        eprintln!("{}\n at stitched compilation", e.clone());
                        Err(e)
                    }
                    v => v,
                }
            })
            .filter(|r| r.is_ok())
            .map(|r| r.unwrap())
            .collect();
        if err { Err(()) } else { Ok(compiled) }
    }

    /// Blocks until every compiler worker has exited.
    pub(crate) fn wait(&self) {
        let (lock, completion) = &self.worker_completion;
        let mut guard = lock.lock().unwrap();
        while *guard != 0 {
            guard = completion.wait(guard).unwrap();
        }
    }
}

impl Stitcher {
    /// Create a new empty Stitcher with the provided header.
    pub fn new(header: Header) -> Self {
        Self {
            header,
            chunks: Vec::new(),
            full_len: 0,
        }
    }
    /// Push a chunk onto the Stitcher.
    ///
    /// Pushing a chunk onto a Stitcher without also submitting the chunk for compilation will cause errors.
    /// The reason this does not automatically submit the chunk is in case the chunk is reused.
    pub fn push(&mut self, chunk: &Chunk) {
        self.chunks.push(chunk.into());
        self.full_len += chunk.block_count();
    }
    /// Puts this Stitcher in the compilation queue.
    /// Also divides it up into multiple functions if it is too long.
    pub fn stitch(mut self, internals: &GlobalInternals, size_limit: usize) -> Result<(), String> {
        if self.full_len > size_limit {
            let mut to_sub: Vec<usize> = Vec::new();
            for (entry_index, entry) in self.chunks.iter().enumerate() {
                if entry.len > 2 {
                    to_sub.push(entry_index);
                }
            }
            to_sub.sort_by_key(|entry_index| self.chunks[*entry_index].len);
            while self.full_len > size_limit {
                let sub_index = match to_sub.pop() {
                    Some(t) => t,
                    None => {
                        return Err(
                            "Ran out of chunks to sub before reducing size below requirement"
                                .to_string(),
                        );
                    }
                };
                let chunk = self.chunks.get_mut(sub_index).unwrap();
                let old_len = chunk.len;
                match chunk.sub(internals) {
                    Ok(chunk_id) => {
                        chunk.id = chunk_id;
                        chunk.len = 2;
                        self.full_len -= old_len;
                        self.full_len += 2;
                    }
                    Err(e) => return Err(format!("{}\nat stitcher size reduction", e)),
                }
            }
        }
        internals.stitch.push((
            self.header,
            self.chunks.iter().map(|chunk| chunk.id).collect(),
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{AtomicMangler, GlobalInternals, LineInternals, Mangler, Stitcher};
    use crate::low::raw::{Block, Chunk, Control, Header};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    fn wait_chunk(internals: &GlobalInternals) -> Chunk {
        let mut chunk = Chunk::new(internals);
        chunk.push(
            Block::action(Control::Wait {
                params: (None,),
                tags: (None,),
            })
            .unwrap(),
        );
        chunk
    }

    #[test]
    fn line_mangler_starts_at_zero_and_clones_are_independent() {
        let mut line = LineInternals::new();
        assert_eq!(line.op_var(), "df-utils-internals-op:0");
        assert_eq!(line.op_var(), "df-utils-internals-op:1");

        let mut cloned = line.clone();
        assert_eq!(cloned.op_var(), "df-utils-internals-op:2");

        assert_eq!(line.op_var(), "df-utils-internals-op:2");
    }

    #[test]
    fn mangler_allocates_monotonic_ids_and_names() {
        let mangler = Mangler::new();
        let mut mangler = mangler;
        assert_eq!(mangler.id(), 0);
        assert_eq!(mangler.id(), 1);

        let mangler = AtomicMangler::new();
        assert_eq!(mangler.id(), 0);
        assert_eq!(mangler.id(), 1);
        assert_eq!(mangler.name(), "df-utils-internals:2");
    }

    #[test]
    fn global_internals_runs_submitted_tasks_and_tracks_errors() {
        let internals = GlobalInternals::new(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let task_calls = calls.clone();

        internals.submit(move |_| {
            task_calls.fetch_add(1, SeqCst);
        });
        internals.mark_to_finish();
        internals.run();

        assert_eq!(calls.load(SeqCst), 1);
        assert!(!internals.errored());

        internals.error();
        assert!(internals.errored());
    }

    #[test]
    fn chunk_ids_are_unique_in_submission_order() {
        let internals = GlobalInternals::new(1);
        let first = Chunk::new(&internals);
        let second = Chunk::new(&internals);

        assert_ne!(first.id(), second.id());
        assert_eq!(first.id(), 0);
        assert_eq!(second.id(), 1);
    }

    #[test]
    fn stitcher_accepts_chunks_below_the_size_limit() {
        let internals = GlobalInternals::new(1);
        let chunk = wait_chunk(&internals);
        let header = Header::function("main", true).unwrap();

        let mut stitcher = Stitcher::new(header);
        stitcher.push(&chunk);
        assert_eq!(stitcher.full_len, 1);
        assert_eq!(stitcher.chunks[0].id, chunk.id());

        stitcher.stitch(&internals, 10).unwrap();
        let request = internals.stitch.pop().unwrap();
        assert_eq!(request.1, vec![chunk.id()]);
    }

    #[test]
    fn stitcher_reduces_equal_sized_chunks_without_panicking() {
        let internals = GlobalInternals::new(1);
        let mut second = wait_chunk(&internals);

        second.push(
            Block::action(Control::Wait {
                params: (None,),
                tags: (None,),
            })
            .unwrap(),
        );
        second.push(
            Block::action(Control::Wait {
                params: (None,),
                tags: (None,),
            })
            .unwrap(),
        );

        let mut equal_first = wait_chunk(&internals);
        equal_first.push(
            Block::action(Control::Wait {
                params: (None,),
                tags: (None,),
            })
            .unwrap(),
        );
        equal_first.push(
            Block::action(Control::Wait {
                params: (None,),
                tags: (None,),
            })
            .unwrap(),
        );

        let mut stitcher = Stitcher::new(Header::function("main", true).unwrap());
        stitcher.push(&equal_first);
        stitcher.push(&second);

        assert_eq!(stitcher.full_len, 6);
        assert!(stitcher.stitch(&internals, 4).is_ok());
        assert_eq!(internals.chunk_queue.pop().is_some(), true);

        let main_request = internals.stitch.pop();
        assert!(main_request.is_some());
    }

    #[test]
    fn stitcher_reports_when_chunks_cannot_be_reduced_enough() {
        let internals = GlobalInternals::new(1);
        let chunk = wait_chunk(&internals);
        let mut stitcher = Stitcher::new(Header::function("main", true).unwrap());
        stitcher.push(&chunk);

        let error = stitcher.stitch(&internals, 0).unwrap_err();
        assert_eq!(
            error,
            "Ran out of chunks to sub before reducing size below requirement"
        );
    }

    #[test]
    fn complete_sorts_chunks_by_id_and_assembles_in_requested_order() {
        let internals = GlobalInternals::new(1);
        let mut first = wait_chunk(&internals);
        first
            .io
            .insert("first".to_string(), crate::low::raw::ParameterType::Number);
        let mut second = wait_chunk(&internals);
        second
            .io
            .insert("second".to_string(), crate::low::raw::ParameterType::Text);

        let header = Header::function("main", true).unwrap();
        let mut stitcher = Stitcher::new(header);
        stitcher.push(&second);
        stitcher.push(&first);
        stitcher.stitch(&internals, 100).unwrap();

        internals
            .chunk_queue
            .push((second.clone(), "second chunk".to_string()));
        internals
            .chunk_queue
            .push((first.clone(), "first chunk".to_string()));
        internals.mark_to_finish();
        internals.run();

        assert!(!internals.errored());

        let output = internals.complete().unwrap();
        assert_eq!(output.len(), 1);
        assert!(output[0].starts_with("H4sI"));
    }
}

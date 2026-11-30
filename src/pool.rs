// A few worker threads for drawing big frames in parallel. They sleep on a
// condition variable between frames (no CPU when idle); starting threads
// per frame instead cost ~0.25 ms for 8 of them, measured.
use std::sync::{Arc, Condvar, Mutex};

struct State {
    // The job being run: a type-erased &(dyn Fn(usize) + Sync), valid until
    // run() returns, which waits for every task to finish.
    job: Option<(usize, usize)>,
    tasks: usize,
    next: usize,
    done: usize,
    quit: bool,
}

pub struct Pool {
    shared: Arc<(Mutex<State>, Condvar, Condvar)>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Pool {
    pub fn new(workers: usize) -> Pool {
        let shared = Arc::new((Mutex::new(State { job: None, tasks: 0, next: 0, done: 0, quit: false }), Condvar::new(), Condvar::new()));
        let threads = (0..workers)
            .map(|_| {
                let shared = shared.clone();
                std::thread::Builder::new().stack_size(256 * 1024).spawn(move || worker(&shared)).unwrap()
            })
            .collect();
        Pool { shared, threads }
    }

    /// Threads that run tasks, counting the caller.
    pub fn size(&self) -> usize {
        self.threads.len() + 1
    }

    /// Run f(0..tasks) across the workers and this thread; returns when all
    /// are done.
    pub fn run(&self, tasks: usize, f: &(dyn Fn(usize) + Sync)) {
        if tasks == 0 {
            return;
        }
        let (lock, work, finished) = &*self.shared;
        let raw: *const (dyn Fn(usize) + Sync) = f;
        // SAFETY: the pointer is only used until this call returns.
        let parts: (usize, usize) = unsafe { std::mem::transmute(raw) };
        {
            let mut s = lock.lock().unwrap();
            *s = State { job: Some(parts), tasks, next: 0, done: 0, quit: false };
        }
        work.notify_all();
        // Take tasks here too.
        loop {
            let i = {
                let mut s = lock.lock().unwrap();
                if s.next >= s.tasks {
                    break;
                }
                s.next += 1;
                s.next - 1
            };
            f(i);
            let mut s = lock.lock().unwrap();
            s.done += 1;
        }
        let mut s = lock.lock().unwrap();
        while s.done < s.tasks {
            s = finished.wait(s).unwrap();
        }
        s.job = None;
    }
}

fn worker(shared: &(Mutex<State>, Condvar, Condvar)) {
    let (lock, work, finished) = shared;
    let mut s = lock.lock().unwrap();
    loop {
        if s.quit {
            return;
        }
        match s.job {
            Some(parts) if s.next < s.tasks => {
                let i = s.next;
                s.next += 1;
                drop(s);
                // SAFETY: run() keeps the closure alive until done == tasks.
                let f: *const (dyn Fn(usize) + Sync) = unsafe { std::mem::transmute(parts) };
                unsafe { (*f)(i) };
                s = lock.lock().unwrap();
                s.done += 1;
                if s.done == s.tasks {
                    finished.notify_all();
                }
            }
            _ => s = work.wait(s).unwrap(),
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().quit = true;
        self.shared.1.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn runs_every_task_once() {
        let pool = Pool::new(3);
        for tasks in [0, 1, 5, 64] {
            let hits: Vec<AtomicUsize> = (0..tasks).map(|_| AtomicUsize::new(0)).collect();
            pool.run(tasks, &|i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
        }
    }
}

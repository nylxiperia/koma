//! Boa microtasks run in FIFO order. Native futures borrow the same context
//! only while polled, and sleep on Tokio's waker between I/O completions.
use boa_engine::{
    Context, JsNativeError, JsResult, JsValue,
    builtins::promise::{OperationType, Promise, PromiseState},
    context::HostHooks,
    job::{BoxedFuture, Job, JobExecutor, NativeAsyncJob},
    object::{JsObject, builtins::JsPromise},
};
use std::{
    cell::RefCell, collections::VecDeque, future::poll_fn, rc::Rc, task::Poll, time::Duration,
};

#[derive(Default)]
pub struct Jobs {
    rejected: RefCell<Vec<JsObject<Promise>>>,
    ready: RefCell<VecDeque<Job>>,
    incoming: RefCell<Vec<NativeAsyncJob>>,
}

impl HostHooks for Jobs {
    fn promise_rejection_tracker(
        &self,
        promise: &JsObject<Promise>,
        op: OperationType,
        _: &mut Context,
    ) {
        match op {
            OperationType::Reject => self.rejected.borrow_mut().push(promise.clone()),
            OperationType::Handle => self
                .rejected
                .borrow_mut()
                .retain(|p| !JsObject::equals(p, promise)),
        }
    }
}

impl JobExecutor for Jobs {
    fn enqueue_job(self: Rc<Self>, job: Job, _: &mut Context) {
        match job {
            Job::AsyncJob(task) | Job::FinalizationRegistryCleanupJob(task) => {
                self.incoming.borrow_mut().push(task);
            }
            Job::TimeoutJob(timer) => {
                self.incoming
                    .borrow_mut()
                    .push(NativeAsyncJob::new(async move |ctx| {
                        tokio::time::sleep(Duration::from_millis(timer.timeout().as_millis()))
                            .await;
                        if timer.cancelled() {
                            Ok(JsValue::undefined())
                        } else {
                            timer.call(&mut ctx.borrow_mut())
                        }
                    }));
            }
            Job::IntervalJob(timer) => {
                self.incoming
                    .borrow_mut()
                    .push(NativeAsyncJob::new(async move |ctx| {
                        while !timer.cancelled() {
                            tokio::time::sleep(Duration::from_millis(
                                timer.interval().as_millis().max(1),
                            ))
                            .await;
                            if !timer.cancelled() {
                                timer.call(&mut ctx.borrow_mut())?;
                            }
                        }
                        Ok(JsValue::undefined())
                    }));
            }
            _ => self.ready.borrow_mut().push_back(job),
        }
    }

    fn run_jobs(self: Rc<Self>, ctx: &mut Context) -> JsResult<()> {
        // Yield periodically even for a self-replenishing microtask chain.
        for _ in 0..1024 {
            let Some(job) = self.ready.borrow_mut().pop_front() else {
                break;
            };
            match job {
                Job::PromiseJob(p) => p.call(ctx)?,
                Job::GenericJob(g) => g.call(ctx)?,
                _ => {
                    return Err(JsNativeError::error()
                        .with_message("unsupported Boa job")
                        .into());
                }
            };
        }
        ctx.clear_kept_objects();
        Ok(())
    }
}

impl Jobs {
    pub fn context(self: &Rc<Self>) -> JsResult<Context> {
        Context::builder()
            .job_executor(self.clone())
            .host_hooks(self.clone())
            .build()
    }

    pub fn is_idle(&self) -> bool {
        self.ready.borrow().is_empty() && self.incoming.borrow().is_empty()
    }

    // Only report rejections still unhandled after the microtask checkpoint.
    pub fn report_rejections(&self) {
        for rejected in self.rejected.take() {
            if let PromiseState::Rejected(reason) = JsPromise::from(rejected).state() {
                eprintln!("Source promise rejected: {}", reason.display());
            }
        }
    }

    pub async fn next<'a>(
        &self,
        ctx: &'a RefCell<&mut Context>,
        running: &mut Vec<BoxedFuture<'a>>,
        deadline: Option<tokio::time::Instant>,
    ) -> JsResult<()> {
        for job in self.incoming.take() {
            running.push(Box::pin(job.call(ctx)));
        }
        let next = poll_fn(|cx| {
            for i in 0..running.len() {
                if let Poll::Ready(result) = running[i].as_mut().poll(cx) {
                    drop(running.swap_remove(i));
                    return Poll::Ready(result.map(|_| ()));
                }
            }
            if self.is_idle() {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        });
        // Wake the worker to reap expired calls even when every native job
        // is sleeping. The jobs themselves can be shared by other calls.
        if let Some(at) = deadline {
            tokio::select! {
                () = tokio::time::sleep_until(at) => Ok(()),
                result = next => result,
            }
        } else {
            next.await
        }
    }
}

//! Drive `QuickJS` microtasks after each call or native completion. Futures and
//! JS handles live inside `Context::with`, never across threads or runtimes.
use rquickjs::{
    CatchResultExt, Context, Ctx, Exception, Function, Promise, Result, Runtime, Value,
    promise::PromiseState,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    future::poll_fn,
    pin::Pin,
    rc::Rc,
    task::Poll,
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

use crate::{SourceJsError, SourceJsResult};

type Rejections<'js> = RefCell<HashMap<Value<'js>, Value<'js>>>;

// Wait until the host has read command results and JS has attached handlers.
pub fn report_rejections(ctx: &Ctx<'_>) {
    if let Some(rejected) = ctx.userdata::<Rejections>() {
        for reason in rejected.take().into_values() {
            eprintln!("Source promise rejected: {reason:?}");
        }
    }
}

#[derive(Clone)]
pub struct Budget {
    deadline: Rc<Cell<Instant>>,
    closed: watch::Receiver<()>,
}

impl Budget {
    pub fn new(deadline: Instant, closed: watch::Receiver<()>) -> Self {
        Self {
            deadline: Rc::new(Cell::new(deadline)),
            closed,
        }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline.get()
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline() || self.closed.has_changed().is_err()
    }

    pub fn context(&self, heap_limit: usize) -> Result<Context> {
        let runtime = Runtime::new()?;
        runtime.set_memory_limit(heap_limit);
        runtime.set_max_stack_size(512 * 1024);
        let budget = self.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || budget.expired())));
        runtime.set_host_promise_rejection_tracker(Some(Box::new(
            |ctx, promise, reason, handled| {
                if let Some(rejected) = ctx.userdata::<Rejections>() {
                    if handled {
                        rejected.borrow_mut().remove(&promise);
                    } else {
                        rejected.borrow_mut().insert(promise, reason);
                    }
                }
            },
        )));
        let context = Context::full(&runtime)?;
        context.with(|ctx| {
            ctx.store_userdata(Rejections::default())
                .map(|_| ())
                .map_err(|_| rquickjs::Error::Unknown)
        })?;
        Ok(context)
    }
}

// Native work enqueued by a promise continuation inherits its caller's
// deadline. A completed call can leave background timers behind.
#[derive(Clone, Default)]
pub struct Operation(Rc<Cell<Option<Instant>>>);

const MAX_JOBS: usize = 256;

struct SharedLogin<'js> {
    owner: Operation,
    result: Rc<Promise<'js>>,
}

struct Job<'js> {
    reject: Function<'js>,
    owner: Operation,
    future: Pin<Box<dyn Future<Output = Result<()>> + 'js>>,
}

pub struct Jobs<'js> {
    pub budget: Budget,
    current: RefCell<Operation>,
    queue: RefCell<Vec<Job<'js>>>,
    polling: Cell<usize>,
    login: RefCell<Option<SharedLogin<'js>>>,
    timeout: Duration,
}

impl<'js> Jobs<'js> {
    pub fn new(budget: Budget, timeout: Duration) -> Rc<Self> {
        Rc::new(Self {
            current: RefCell::default(),
            queue: RefCell::default(),
            polling: Cell::default(),
            login: RefCell::default(),
            timeout,
            budget,
        })
    }

    pub fn begin(&self, deadline: Instant) -> Operation {
        let owner = Operation(Rc::new(Cell::new(Some(deadline))));
        self.activate(&owner);
        owner
    }

    pub fn activate(&self, owner: &Operation) {
        self.current.replace(owner.clone());
        self.set_deadline(owner.0.get());
    }

    pub fn set_deadline(&self, deadline: Option<Instant>) {
        self.budget.deadline.set(self.deadline_or_timeout(deadline));
    }

    pub fn cleanup_deadline(&self) -> Instant {
        const CLEANUP_CAP: Duration = Duration::from_millis(200);
        let now = Instant::now();
        let cap = self.timeout.min(CLEANUP_CAP);
        now.checked_add(cap).unwrap_or(now)
    }

    pub fn current_deadline(&self) -> Instant {
        self.deadline_or_timeout(self.current.borrow().0.get())
    }

    fn deadline_or_timeout(&self, deadline: Option<Instant>) -> Instant {
        deadline.unwrap_or_else(|| {
            let now = Instant::now();
            now.checked_add(self.timeout).unwrap_or(now)
        })
    }

    pub fn end(&self, owner: &Operation, cancelled: bool) {
        owner.0.set(None);
        if cancelled {
            // Cancellation handlers must not inherit another request's jobs.
            self.current.take();
            // Reject outside the borrow. QuickJS may re-enter native callbacks.
            let cancelled: Vec<_> = self
                .queue
                .borrow_mut()
                .extract_if(.., |job| Rc::ptr_eq(&job.owner.0, &owner.0))
                .collect();
            for Job { reject, future, .. } in cancelled {
                drop(future);
                let ctx = reject.ctx();
                let abort = || -> Result<()> {
                    let reason =
                        Exception::from_message(ctx.clone(), "source operation cancelled")?;
                    reason
                        .as_object()
                        .prop("name", rquickjs::object::Property::from("AbortError"))?;
                    reject.call((reason,))
                };
                if let Err(err) = abort().catch(ctx) {
                    eprintln!("Failed to cancel source job: {err}");
                }
            }
        }
    }

    pub fn enqueue(
        &self,
        ctx: &Ctx<'js>,
        future: impl Future<Output = Result<Value<'js>>> + 'js,
    ) -> Result<Promise<'js>> {
        self.enqueue_for(ctx, self.current.borrow().clone(), future)
    }

    fn enqueue_for(
        &self,
        ctx: &Ctx<'js>,
        owner: Operation,
        future: impl Future<Output = Result<Value<'js>>> + 'js,
    ) -> Result<Promise<'js>> {
        let (promise, resolve, reject) = ctx.promise()?;
        if self.queue.borrow().len() + self.polling.get() >= MAX_JOBS {
            reject.call::<_, ()>((Exception::from_message(
                ctx.clone(),
                "source job queue limit reached",
            )?,))?;
            return Ok(promise);
        }
        self.queue.borrow_mut().push(Job {
            owner,
            reject: reject.clone(),
            future: Box::pin(async move {
                let ctx = reject.ctx();
                match future.await {
                    Ok(value) => resolve.call((value,)),
                    Err(rquickjs::Error::Exception) => reject.call((ctx.catch(),)),
                    Err(err) => {
                        let message = crate::bridge::unwrap_host_error(&err)
                            .map_or_else(|| err.to_string(), str::to_owned);
                        reject.call((Exception::from_message(ctx.clone(), &message)?,))
                    }
                }
            }),
        });
        Ok(promise)
    }

    // Start login on a separate native turn. Each waiter is another job, so
    // the JS retry after await runs under that waiter's own operation.
    pub fn join_login(
        &self,
        ctx: &Ctx<'js>,
        login: Option<Function<'js>>,
    ) -> Result<Option<Promise<'js>>> {
        let current = self
            .login
            .borrow()
            .as_ref()
            .map(|login| login.result.clone());
        let result = if let Some(result) = current {
            result
        } else {
            let Some(login) = login else { return Ok(None) };
            let owner = Operation::default();
            let start = self.enqueue_for(
                ctx,
                owner.clone(),
                std::future::ready(Ok(Value::new_undefined(ctx.clone()))),
            )?;
            let result = Rc::new(login.call::<_, Promise>((start,))?);
            self.login.replace(Some(SharedLogin {
                owner,
                result: result.clone(),
            }));
            result
        };
        // next() polls the queue after every JS microtask checkpoint.
        self.enqueue(
            ctx,
            poll_fn(move |_| result.result().map_or(Poll::Pending, Poll::Ready)),
        )
        .map(Some)
    }

    pub fn reap_login(&self) {
        let finished = self.login.borrow_mut().take_if(|login| {
            login.result.state() != PromiseState::Pending || Rc::strong_count(&login.result) == 1
        });
        if let Some(login) = finished {
            self.end(&login.owner, login.result.state() == PromiseState::Pending);
        }
    }

    pub fn is_idle(&self) -> bool {
        self.queue.borrow().is_empty()
    }

    pub async fn next(&self) -> Result<()> {
        poll_fn(|cx| {
            // A resolver may re-enter the bridge. Keep the queue available
            // during polling and checkpoint JS before the next completion.
            let mut running = self.queue.take();
            self.polling.set(running.len());
            let mut result = Poll::Pending;
            for i in 0..running.len() {
                self.activate(&running[i].owner);
                if self.budget.expired() {
                    result = Poll::Ready(Ok(()));
                    break;
                }
                if let Poll::Ready(done) = running[i].future.as_mut().poll(cx) {
                    running.swap_remove(i);
                    result = Poll::Ready(done);
                    break;
                }
            }
            self.polling.set(0);
            running.append(&mut self.queue.borrow_mut());
            self.queue.replace(running);
            result
        })
        .await
    }

    pub async fn settle(
        &self,
        ctx: &Ctx<'js>,
        promise: &Promise<'js>,
    ) -> SourceJsResult<Value<'js>> {
        loop {
            if self.budget.expired() {
                return Err(SourceJsError::Timeout("compute"));
            }
            drain(ctx)?;
            if let Some(result) = promise.result() {
                return Ok(result.catch(ctx)?);
            }
            if self.is_idle() {
                return Err(SourceJsError::Script("compute never settled".into()));
            }
            self.next().await.catch(ctx)?;
        }
    }
}

pub fn drain(ctx: &Ctx<'_>) -> SourceJsResult<()> {
    ctx.drain_jobs().map_err(|err| match err.into_value(ctx) {
        Ok(value) => SourceJsError::from(rquickjs::CaughtError::from_error(ctx, ctx.throw(value))),
        Err(err) => err.into(),
    })
}

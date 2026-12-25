//! Drive `QuickJS` microtasks after each call or native completion. Futures and
//! JS handles live inside `Context::with`, never across threads or runtimes.
use rquickjs::{CatchResultExt, Context, Ctx, Promise, Result, Runtime, Value};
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

    pub fn context(&self) -> Result<Context> {
        let runtime = Runtime::new()?;
        runtime.set_memory_limit(256 * 1024 * 1024);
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
#[derive(Clone)]
pub struct Operation(Rc<Cell<Option<Instant>>>);

struct Job<'js> {
    owner: Operation,
    future: Pin<Box<dyn Future<Output = Result<()>> + 'js>>,
}

pub struct Jobs<'js> {
    pub budget: Budget,
    current: RefCell<Operation>,
    queue: RefCell<Vec<Job<'js>>>,
    timeout: Duration,
}

impl<'js> Jobs<'js> {
    pub fn new(budget: Budget, timeout: Duration) -> Rc<Self> {
        Rc::new(Self {
            current: RefCell::new(Operation(Rc::default())),
            queue: RefCell::default(),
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
        let deadline = owner.0.get().unwrap_or_else(|| {
            let now = Instant::now();
            now.checked_add(self.timeout).unwrap_or(now)
        });
        self.budget.deadline.set(deadline);
    }

    pub fn end(&self, owner: &Operation, cancelled: bool) {
        if cancelled {
            self.queue
                .borrow_mut()
                .retain(|job| !Rc::ptr_eq(&job.owner.0, &owner.0));
        }
        owner.0.set(None);
    }

    pub fn enqueue(&self, future: impl Future<Output = Result<()>> + 'js) {
        self.queue.borrow_mut().push(Job {
            owner: self.current.borrow().clone(),
            future: Box::pin(future),
        });
    }

    pub fn is_idle(&self) -> bool {
        self.queue.borrow().is_empty()
    }

    pub async fn next(&self) -> Result<()> {
        poll_fn(|cx| {
            // A resolver may re-enter the bridge. Keep the queue available
            // during polling and checkpoint JS before the next completion.
            let mut running = self.queue.take();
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

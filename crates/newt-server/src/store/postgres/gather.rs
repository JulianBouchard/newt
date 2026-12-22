//! Statements shared between sessions: work that arrives while every lane is
//! busy waits and goes out together in the next statement. A quiet store
//! sends each piece at once on its own; a busy one sends a few large
//! statements instead of thousands of small ones.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::store::StoreError;

/// The most pieces of work one statement carries.
const BATCH: usize = 256;

/// A statement several callers' work can share.
pub(super) trait Statement: Send + Sync + 'static {
    type Work: Send + Sync + 'static;
    type Answer: Send + 'static;

    /// Runs one statement on all of `work`, all or nothing, and answers each
    /// piece in order.
    fn run(
        &self,
        work: &[Self::Work],
    ) -> impl Future<Output = Result<Vec<Self::Answer>, sqlx::Error>> + Send;
}

type Answered<S> = Result<<S as Statement>::Answer, StoreError>;

/// One caller's work and where its answer goes.
type Piece<S> = (<S as Statement>::Work, oneshot::Sender<Answered<S>>);

/// A queue of work whose pieces share statements.
pub(super) struct Gather<S: Statement> {
    queue: mpsc::UnboundedSender<Piece<S>>,
}

impl<S: Statement> Clone for Gather<S> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
        }
    }
}

impl<S: Statement> std::fmt::Debug for Gather<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Gather").finish_non_exhaustive()
    }
}

impl<S: Statement> Gather<S> {
    /// Runs the queued work, at most `lanes` statements at a time.
    pub(super) fn start(statement: S, lanes: usize) -> Self {
        let (queue, mut waiting) = mpsc::unbounded_channel::<Piece<S>>();
        let statement = Arc::new(statement);
        let lanes = Arc::new(Semaphore::new(lanes));
        tokio::spawn(async move {
            while let Ok(lane) = Arc::clone(&lanes).acquire_owned().await {
                let mut pieces = Vec::new();
                if waiting.recv_many(&mut pieces, BATCH).await == 0 {
                    return;
                }
                let statement = Arc::clone(&statement);
                tokio::spawn(async move {
                    let (work, callers): (Vec<_>, Vec<_>) = pieces.into_iter().unzip();
                    let answers = together_or_alone(&*statement, &work).await;
                    drop(lane);
                    for (caller, answer) in callers.into_iter().zip(answers) {
                        let _caller_gone = caller.send(answer);
                    }
                });
            }
        });
        Self { queue }
    }

    /// Queues `work` and resolves with its answer. The work is sent even if
    /// the caller stops waiting.
    pub(super) fn submit(
        &self,
        work: S::Work,
    ) -> impl Future<Output = Answered<S>> + Send + use<S> {
        let (answer, answered) = oneshot::channel();
        let queued = self.queue.send((work, answer)).is_ok();
        async move {
            if !queued {
                return Err(StoreError::new("the store's writer has stopped"));
            }
            answered
                .await
                .map_err(|_| StoreError::new("the store's writer stopped before it answered"))?
        }
    }
}

/// Runs `statement` on all of `work`. When Postgres refuses it, which undoes
/// all of it, each piece is tried on its own, so one piece Postgres will not
/// take fails alone.
async fn together_or_alone<S: Statement>(statement: &S, work: &[S::Work]) -> Vec<Answered<S>> {
    let error = match statement.run(work).await {
        Ok(answers) => return answers.into_iter().map(Ok).collect(),
        Err(error) => error,
    };
    let refused = matches!(error, sqlx::Error::Database(_));
    if work.len() == 1 || !refused {
        let error = error.to_string();
        return work
            .iter()
            .map(|_| Err(StoreError::new(error.clone())))
            .collect();
    }
    let mut answers = Vec::with_capacity(work.len());
    for piece in work.chunks(1) {
        answers.push(match statement.run(piece).await {
            Ok(mut answer) => answer
                .pop()
                .ok_or_else(|| StoreError::new("the statement answered nothing")),
            Err(error) => Err(error.into()),
        });
    }
    answers
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use std::sync::Mutex;

    use super::*;

    /// Doubles numbers, one statement per permit, and records how many each
    /// statement carried.
    #[derive(Clone)]
    struct Double {
        permits: Arc<Semaphore>,
        carried: Arc<Mutex<Vec<usize>>>,
    }

    impl Double {
        fn with_permits(permits: usize) -> Self {
            Self {
                permits: Arc::new(Semaphore::new(permits)),
                carried: Arc::default(),
            }
        }

        fn carried(&self) -> Vec<usize> {
            self.carried.lock().unwrap().clone()
        }
    }

    impl Statement for Double {
        type Work = i32;
        type Answer = i32;

        async fn run(&self, work: &[i32]) -> Result<Vec<i32>, sqlx::Error> {
            self.carried.lock().unwrap().push(work.len());
            let permit = self.permits.acquire().await;
            permit.map_err(|_| sqlx::Error::PoolClosed)?.forget();
            Ok(work.iter().map(|number| number * 2).collect())
        }
    }

    #[tokio::test]
    async fn work_that_arrives_while_the_lane_is_busy_goes_out_together() {
        let double = Double::with_permits(0);
        let gather = Gather::start(double.clone(), 1);

        let first = tokio::spawn(gather.submit(1));
        while double.carried().is_empty() {
            tokio::task::yield_now().await;
        }
        let rest = [2, 3, 4].map(|number| gather.submit(number));
        double.permits.add_permits(2);

        assert_eq!(first.await.unwrap().unwrap(), 2);
        for (answer, expected) in rest.into_iter().zip([4, 6, 8]) {
            assert_eq!(answer.await.unwrap(), expected);
        }
        assert_eq!(double.carried(), [1, 3]);
    }

    #[tokio::test]
    async fn a_lost_connection_fails_every_piece_without_sending_again() {
        let double = Double::with_permits(0);
        double.permits.close();

        let answers = together_or_alone(&double, &[1, 2]).await;

        assert!(answers.iter().all(Result::is_err));
        assert_eq!(double.carried(), [2]);
    }
}

// SPDX-License-Identifier: Apache-2.0

//! One-shot activation transaction. Workers never acquire CPU-manager locks.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use super::{Error, Result, VcpuState};

#[derive(Default, PartialEq, Eq)]
enum Decision {
    #[default]
    Pending,
    Run,
    Abort,
}

#[derive(Default)]
struct State {
    ready: usize,
    error: Option<Error>,
    decision: Decision,
}

#[derive(Default)]
pub(super) struct Startup {
    state: Mutex<State>,
    changed: Condvar,
    cancelled: AtomicBool,
}

impl Startup {
    pub(super) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn fail(&self, error: Error) {
        let mut state = self.state.lock().unwrap();
        if state.decision == Decision::Pending {
            state.error = Some(error);
            state.decision = Decision::Abort;
            self.cancelled.store(true, Ordering::Release);
            self.changed.notify_all();
        }
    }

    fn abort(&self) {
        let mut state = self.state.lock().unwrap();
        state.decision = Decision::Abort;
        self.cancelled.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    /// The guard covers errors, early returns, and unwinding before readiness.
    /// No injected/OS operation runs while holding the state mutex.
    pub(super) fn initialize(&self, vcpu_id: u32, init: impl FnOnce() -> Result<()>) -> bool {
        let mut guard = Initializing {
            startup: self,
            vcpu_id,
            finished: false,
        };
        if let Err(source) = init() {
            self.fail(Error::Initialization {
                vcpu_id,
                source: Box::new(source),
            });
            guard.finished = true;
            return false;
        }
        guard.finished = true;
        let mut state = self.state.lock().unwrap();
        if state.decision == Decision::Pending {
            state.ready += 1;
            self.changed.notify_all();
        }
        while state.decision == Decision::Pending {
            state = self.changed.wait(state).unwrap();
        }
        state.decision == Decision::Run
    }

    pub(super) fn wait_ready(&self, expected: usize) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        while state.decision == Decision::Pending && state.ready != expected {
            state = self.changed.wait(state).unwrap();
        }
        if state.decision == Decision::Abort {
            Err(state.error.take().unwrap_or(Error::ActivationCancelled))
        } else {
            Ok(())
        }
    }

    fn run(&self) {
        let mut state = self.state.lock().unwrap();
        assert!(state.decision == Decision::Pending);
        state.decision = Decision::Run;
        self.changed.notify_all();
    }
}

struct Initializing<'a> {
    startup: &'a Startup,
    vcpu_id: u32,
    finished: bool,
}

impl Drop for Initializing<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.startup
                .fail(Error::InitializationAbandoned(self.vcpu_id));
        }
    }
}

/// Own every spawned handle until publication. Dropping on *any* parent-side
/// exit aborts and joins, without signals or CPU-manager/vCPU locks.
pub(super) struct Activation {
    pub(super) startup: Arc<Startup>,
    handles: Vec<(u32, JoinHandle<()>)>,
    leader: Arc<AtomicI32>,
    original_leader: i32,
    pause: Arc<AtomicBool>,
    original_pause: bool,
    pause_changed: bool,
    committed: bool,
}

impl Activation {
    pub(super) fn new(expected: usize, leader: Arc<AtomicI32>, pause: Arc<AtomicBool>) -> Self {
        Self {
            startup: Arc::new(Startup::default()),
            handles: Vec::with_capacity(expected),
            original_leader: leader.load(Ordering::Acquire),
            leader,
            original_pause: pause.load(Ordering::SeqCst),
            pause,
            pause_changed: false,
            committed: false,
        }
    }

    pub(super) fn set_paused(&mut self, paused: bool) {
        self.pause_changed = true;
        self.pause.store(paused, Ordering::SeqCst);
    }

    pub(super) fn spawn(
        &mut self,
        id: u32,
        spawn: impl FnOnce() -> Result<JoinHandle<()>>,
    ) -> Result<()> {
        match spawn() {
            Ok(handle) => {
                self.handles.push((id, handle));
                Ok(())
            }
            Err(error) => {
                // Preserve an earlier worker failure if it won the race.
                self.startup.fail(error);
                self.startup.wait_ready(0)
            }
        }
    }

    pub(super) fn commit(&mut self, states: &Mutex<Vec<VcpuState>>, inserting: bool) {
        {
            let mut states = states.lock().unwrap();
            // Validate before moving any handles: an unwinding parent must
            // still own every worker until publication can complete.
            for (id, _) in &self.handles {
                assert!(!states[*id as usize].active());
            }
            for (id, handle) in self.handles.drain(..) {
                let state = &mut states[id as usize];
                // Re-added slots may retain ACKs from their previous threads.
                // Reset only after the whole batch has initialized; aborting
                // an activation must leave inactive and existing slots alone.
                state.kill.store(false, Ordering::SeqCst);
                state.paused.store(false, Ordering::SeqCst);
                state.vcpu_run_interrupted.store(false, Ordering::SeqCst);
                state.pending_removal.store(false, Ordering::SeqCst);
                state.removing = false;
                state.handle = Some(handle);
                state.inserting = inserting;
            }
        }
        self.startup.run();
        self.committed = true;
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.startup.abort();
        for (_, handle) in self.handles.drain(..) {
            // Collect every join. The initiating error (or unwind) takes
            // precedence over secondary worker panics.
            let _ = handle.join();
        }
        // Never reset a live group's leader on a failed hotplug.
        self.leader.store(self.original_leader, Ordering::Release);
        if self.pause_changed {
            self.pause.store(self.original_pause, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;
    use std::{io, panic, thread};

    use vmm_sys_util::errno;

    use super::*;
    use crate::cpu::{
        CoreScheduling, CoreSchedulingLeader, PidCoreSchedulingError, configure_core_scheduling,
    };

    const DEADLINE: Duration = Duration::from_secs(10);

    fn bounded(test: impl FnOnce() + Send + 'static) {
        let (done, wait) = mpsc::channel();
        let handle = thread::spawn(move || {
            test();
            done.send(()).unwrap();
        });
        wait.recv_timeout(DEADLINE)
            .expect("Activation did not complete");
        handle.join().unwrap();
    }

    fn new_activation(expected: usize) -> Activation {
        Activation::new(
            expected,
            Arc::new(AtomicI32::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn states(count: usize) -> Mutex<Vec<VcpuState>> {
        Mutex::new((0..count).map(|_| VcpuState::default()).collect())
    }

    fn join(states: &Mutex<Vec<VcpuState>>) {
        let handles: Vec<_> = states
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|s| s.handle.take())
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    fn no_guest(guest: &Receiver<()>) {
        guest
            .try_recv()
            .expect_err("Failed batch executed guest code");
    }

    #[test]
    fn all_workers_ready_before_commit_and_execution() {
        bounded(|| {
            let mut activation = new_activation(2);
            let states = states(2);
            let (entered, entered_rx) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let (guest, guest_rx) = mpsc::channel();
            let startup = Arc::clone(&activation.startup);
            let guest1 = guest.clone();
            activation
                .spawn(0, || {
                    Ok(thread::spawn(move || {
                        if startup.initialize(0, || Ok(())) {
                            guest1.send(()).unwrap();
                        }
                    }))
                })
                .unwrap();
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(1, || {
                    Ok(thread::spawn(move || {
                        if startup.initialize(1, || {
                            entered.send(()).unwrap();
                            release_rx.recv_timeout(DEADLINE).unwrap();
                            Ok(())
                        }) {
                            guest.send(()).unwrap();
                        }
                    }))
                })
                .unwrap();
            entered_rx.recv_timeout(DEADLINE).unwrap();
            no_guest(&guest_rx);
            assert!(states.lock().unwrap().iter().all(|s| !s.active()));
            release.send(()).unwrap();
            activation.startup.wait_ready(2).unwrap();
            no_guest(&guest_rx);
            activation.commit(&states, true);
            for _ in 0..2 {
                guest_rx.recv_timeout(DEADLINE).unwrap();
            }
            assert!(
                states
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|s| s.active() && s.inserting)
            );
            join(&states);
        });
    }

    #[test]
    fn initialization_error_or_panic_cancels_the_complete_batch_and_allows_retry() {
        bounded(|| {
            for failure in 0..3 {
                let mut activation = new_activation(3);
                let states = states(3);
                let (guest, guest_rx) = mpsc::channel();
                for id in 0..3 {
                    let startup = Arc::clone(&activation.startup);
                    let guest = guest.clone();
                    activation
                        .spawn(id, || {
                            Ok(thread::spawn(move || {
                                if startup.initialize(id, || {
                                    if id == 1 {
                                        return match failure {
                                            0 => Err(Error::Affinity(
                                                io::Error::from_raw_os_error(libc::EPERM),
                                            )),
                                            1 => Err(Error::PidCoreScheduling(
                                                PidCoreSchedulingError::Share {
                                                    donor: 123,
                                                    source: io::Error::from_raw_os_error(
                                                        libc::EINVAL,
                                                    ),
                                                },
                                            )),
                                            _ => panic!("Injected initialization panic"),
                                        };
                                    }
                                    Ok(())
                                }) {
                                    guest.send(()).unwrap();
                                }
                            }))
                        })
                        .unwrap();
                }
                let error = activation.startup.wait_ready(3).unwrap_err();
                if failure == 1 {
                    let source = error.into_migration_source();
                    let chain = format!("{source:#}");
                    assert!(chain.contains("vCPU 1"));
                    assert!(chain.contains("PID/TID 123"));
                }
                drop(activation); // Joins even the unwinding worker.
                no_guest(&guest_rx);
                assert!(
                    states
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|s| !s.active() && !s.inserting)
                );
                let mut retry = new_activation(1);
                let startup = Arc::clone(&retry.startup);
                retry
                    .spawn(0, || {
                        Ok(thread::spawn(move || {
                            assert!(startup.initialize(0, || Ok(())));
                        }))
                    })
                    .unwrap();
                retry.startup.wait_ready(1).unwrap();
                retry.commit(&states, false);
                join(&states);
            }
        });
    }

    #[test]
    fn partial_spawn_and_parent_unwind_abort_and_join_workers() {
        bounded(|| {
            for failure in 0..3 {
                let startup = Arc::new(Startup::default());
                let done = Arc::new(AtomicBool::new(false));
                let worker_done = Arc::clone(&done);
                let worker_startup = Arc::clone(&startup);
                let result = panic::catch_unwind(|| -> Result<()> {
                    let mut activation = new_activation(2);
                    activation.startup = Arc::clone(&startup);
                    activation.spawn(0, || {
                        Ok(thread::spawn(move || {
                            assert!(!worker_startup.initialize(0, || Ok(())));
                            worker_done.store(true, Ordering::SeqCst);
                        }))
                    })?;
                    assert!(failure != 2, "Injected parent unwind");
                    activation.spawn(1, || {
                        let error = io::Error::from_raw_os_error(libc::EAGAIN);
                        Err(if failure == 0 {
                            Error::VcpuSpawn(error)
                        } else {
                            Error::EventFdClone(error)
                        })
                    })?;
                    Ok(())
                });
                assert!(result.is_err() || result.unwrap().is_err());
                assert!(done.load(Ordering::SeqCst));
                assert!(startup.cancelled());
            }
        });
    }

    #[test]
    fn cancelled_late_arrival_never_runs() {
        bounded(|| {
            let startup = Startup::default();
            startup.abort();
            assert!(!startup.initialize(0, || Ok(())));
            startup.wait_ready(1).unwrap_err();
        });
    }

    #[test]
    fn leader_failure_cancels_followers_and_restores_initial_election() {
        bounded(|| {
            let mut activation = new_activation(2);
            let leader = Arc::clone(&activation.leader);
            leader.store(CoreSchedulingLeader::Elected as i32, Ordering::Release);
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(0, || {
                    Ok(thread::spawn(move || {
                        assert!(!startup.initialize(0, || {
                            configure_core_scheduling(CoreScheduling::Vm, None, &leader, &startup)
                        }));
                    }))
                })
                .unwrap();
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(1, || {
                    Ok(thread::spawn(move || {
                        assert!(!startup.initialize(1, || Err(Error::ActivationCancelled)));
                    }))
                })
                .unwrap();
            let leader = Arc::clone(&activation.leader);
            activation.startup.wait_ready(2).unwrap_err();
            drop(activation);
            assert_eq!(leader.load(Ordering::Acquire), 0);
        });
    }

    #[test]
    fn hotplug_failure_leaves_existing_threads_and_state_unchanged() {
        bounded(|| {
            let states = states(2);
            let (stop, wait) = mpsc::channel();
            states.lock().unwrap()[0].handle = Some(thread::spawn(move || {
                wait.recv_timeout(DEADLINE).unwrap();
            }));
            let leader = Arc::new(AtomicI32::new(123));
            let pause = Arc::new(AtomicBool::new(false));
            let mut activation = Activation::new(1, Arc::clone(&leader), Arc::clone(&pause));
            // An existing debug vCPU may request a pause during hotplug.
            pause.store(true, Ordering::SeqCst);
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(1, || {
                    Ok(thread::spawn(move || {
                        assert!(!startup.initialize(1, || Err(Error::ActivationCancelled)));
                    }))
                })
                .unwrap();
            activation.startup.wait_ready(1).unwrap_err();
            drop(activation);
            {
                let states = states.lock().unwrap();
                assert!(states[0].active());
                assert!(!states[1].active());
                assert!(!states[1].inserting);
                assert!(!states[0].kill.load(Ordering::SeqCst));
            }
            assert_eq!(leader.load(Ordering::Acquire), 123);
            assert!(pause.load(Ordering::SeqCst));
            stop.send(()).unwrap();
            join(&states);
        });
    }

    #[test]
    fn aborted_initial_activation_restores_its_pause_setting() {
        let mut activation = new_activation(1);
        let pause = Arc::clone(&activation.pause);
        activation.set_paused(true);
        drop(activation);
        assert!(!pause.load(Ordering::SeqCst));
    }

    #[test]
    fn cancellation_before_readiness_joins_late_workers_without_publishing_slots() {
        bounded(|| {
            let mut activation = new_activation(2);
            let states = states(2);
            let (entered, entered_rx) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let (guest, guest_rx) = mpsc::channel();
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(0, || {
                    Ok(thread::spawn(move || {
                        if startup.initialize(0, || {
                            entered.send(()).unwrap();
                            release_rx.recv_timeout(DEADLINE).unwrap();
                            Ok(())
                        }) {
                            guest.send(()).unwrap();
                        }
                    }))
                })
                .unwrap();
            entered_rx.recv_timeout(DEADLINE).unwrap();
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(1, || {
                    Ok(thread::spawn(move || {
                        assert!(!startup.initialize(1, || {
                            Err(Error::SignalHandler(errno::Error::new(libc::EPERM)))
                        }));
                    }))
                })
                .unwrap();
            assert!(matches!(
                activation.startup.wait_ready(2).unwrap_err(),
                Error::Initialization { vcpu_id: 1, .. }
            ));
            release.send(()).unwrap();
            drop(activation);
            no_guest(&guest_rx);
            assert!(
                states
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|state| !state.active() && !state.inserting)
            );
        });
    }

    #[test]
    fn failed_batch_clears_a_published_leader_before_retry() {
        bounded(|| {
            let mut activation = new_activation(1);
            let leader = Arc::clone(&activation.leader);
            let worker_leader = Arc::clone(&leader);
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(0, || {
                    Ok(thread::spawn(move || {
                        assert!(!startup.initialize(0, || {
                            worker_leader.store(123, Ordering::Release);
                            Err(Error::ActivationCancelled)
                        }));
                    }))
                })
                .unwrap();
            activation.startup.wait_ready(1).unwrap_err();
            drop(activation);
            assert_eq!(leader.load(Ordering::Acquire), 0);

            let mut retry = Activation::new(1, leader, Arc::new(AtomicBool::new(false)));
            let states = states(1);
            let startup = Arc::clone(&retry.startup);
            retry
                .spawn(0, || {
                    Ok(thread::spawn(move || {
                        assert!(startup.initialize(0, || Ok(())));
                    }))
                })
                .unwrap();
            retry.startup.wait_ready(1).unwrap();
            retry.commit(&states, false);
            join(&states);
        });
    }

    #[test]
    fn readded_slots_reset_old_acknowledgements_only_on_commit() {
        bounded(|| {
            let states = states(1);
            {
                let mut states = states.lock().unwrap();
                let state = &mut states[0];
                state.kill.store(true, Ordering::SeqCst);
                state.paused.store(true, Ordering::SeqCst);
                state.vcpu_run_interrupted.store(true, Ordering::SeqCst);
                state.pending_removal.store(true, Ordering::SeqCst);
                state.removing = true;
            }
            let mut activation = new_activation(1);
            let startup = Arc::clone(&activation.startup);
            activation
                .spawn(0, || {
                    Ok(thread::spawn(move || {
                        assert!(startup.initialize(0, || Ok(())));
                    }))
                })
                .unwrap();
            activation.startup.wait_ready(1).unwrap();
            assert!(states.lock().unwrap()[0].paused.load(Ordering::SeqCst));
            activation.commit(&states, true);
            {
                let states = states.lock().unwrap();
                let state = &states[0];
                assert!(state.inserting);
                assert!(!state.removing);
                assert!(!state.kill.load(Ordering::SeqCst));
                assert!(!state.paused.load(Ordering::SeqCst));
                assert!(!state.vcpu_run_interrupted.load(Ordering::SeqCst));
                assert!(!state.pending_removal.load(Ordering::SeqCst));
            }
            join(&states);
        });
    }
}

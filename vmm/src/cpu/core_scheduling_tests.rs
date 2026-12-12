// SPDX-License-Identifier: Apache-2.0

use std::error::Error as StdError;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use super::*;
use crate::vm::Error as VmError;

fn donor() -> CoreSchedulingPid {
    CoreSchedulingPid::new(123).unwrap()
}

fn errno(error: &(dyn StdError + 'static)) -> Option<i32> {
    if let Some(error) = error.downcast_ref::<io::Error>() {
        return error.raw_os_error();
    }
    error.source().and_then(errno)
}

#[test]
fn strict_cookie_policy() {
    assert_eq!(
        adopt_core_scheduling_cookie_with(
            donor(),
            |pid| {
                assert_eq!(pid, 123);
                Ok(())
            },
            || Ok(42),
        )
        .unwrap(),
        42
    );
    assert!(matches!(
        adopt_core_scheduling_cookie_with(donor(), |_| Ok(()), || Ok(0)),
        Err(PidCoreSchedulingError::Zero { donor: 123 })
    ));
    for code in [
        libc::ESRCH,
        libc::EPERM,
        libc::EACCES,
        libc::EINVAL,
        libc::ENODEV,
        libc::EIO,
    ] {
        let error = adopt_core_scheduling_cookie_with(
            donor(),
            |_| Err(io::Error::from_raw_os_error(code)),
            || panic!("Must not read or fall back after failed adoption"),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            PidCoreSchedulingError::Share { donor: 123, .. }
        ));
        assert_eq!(errno(&error), Some(code));
    }
    let error = adopt_core_scheduling_cookie_with(
        donor(),
        |_| Ok(()),
        || Err(io::Error::from_raw_os_error(libc::EIO)),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        PidCoreSchedulingError::Read { donor: 123, .. }
    ));
    assert_eq!(errno(&error), Some(libc::EIO));
}

#[test]
fn legacy_unavailable_policy_is_unchanged() {
    for code in [libc::EINVAL, libc::ENODEV] {
        legacy_create_result(Err(io::Error::from_raw_os_error(code))).unwrap();
        legacy_share_result(Err(io::Error::from_raw_os_error(code))).unwrap();
    }
    for policy in [legacy_create_result, legacy_share_result] {
        assert_eq!(
            errno(&policy(Err(io::Error::from_raw_os_error(libc::EPERM))).unwrap_err()),
            Some(libc::EPERM)
        );
    }
}

#[test]
fn restore_and_migration_retain_scheduling_error_sources() {
    for (source, code, operation) in [
        (
            PidCoreSchedulingError::Share {
                donor: 123,
                source: io::Error::from_raw_os_error(libc::ESRCH),
            },
            libc::ESRCH,
            "adopt",
        ),
        (
            PidCoreSchedulingError::Read {
                donor: 123,
                source: io::Error::from_raw_os_error(libc::EIO),
            },
            libc::EIO,
            "read adopted",
        ),
    ] {
        let error = Error::StartRestoreVcpu(Box::new(Error::Initialization {
            vcpu_id: 7,
            source: Box::new(Error::PidCoreScheduling(source)),
        }));
        assert!(error.source().is_some());
        assert_eq!(errno(&error), Some(code));
        let migrated = VmError::CpuManager(error)
            .into_migration_source()
            .context("Failed restoring the VM");
        assert_eq!(errno(migrated.as_ref()), Some(code));
        let chain = format!("{migrated:#}");
        assert!(chain.contains("vCPU 7"));
        assert!(chain.contains("PID/TID 123"));
        assert!(chain.contains("after restore"));
        assert!(chain.contains(operation));
    }
}

#[test]
fn missing_donor_is_checked_without_syscalls() {
    assert!(matches!(
        configure_core_scheduling(
            CoreScheduling::Pid,
            None,
            &AtomicI32::new(0),
            &Startup::default(),
        ),
        Err(Error::CoreSchedulingConfig(_))
    ));
    // An unused donor must not be inspected.
    configure_core_scheduling(
        CoreScheduling::Off,
        Some(donor()),
        &AtomicI32::new(0),
        &Startup::default(),
    )
    .unwrap();
}

struct KernelDonor {
    pid: CoreSchedulingPid,
    cookie: u64,
    release: Option<Sender<()>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl KernelDonor {
    fn new() -> io::Result<Self> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = core_scheduling_create_raw().map(|()| {
                let cookie = core_scheduling_cookie_raw().expect("GET after successful CREATE");
                assert_ne!(cookie, 0, "CREATE succeeded without a cookie");
                // SAFETY: gettid/getpid have no preconditions.
                let tid = unsafe { libc::gettid() };
                // SAFETY: getpid has no preconditions.
                assert_ne!(tid, unsafe { libc::getpid() });
                (CoreSchedulingPid::new(tid).unwrap(), cookie)
            });
            let success = result.is_ok();
            ready_tx.send(result).unwrap();
            if success {
                let _ = wait.recv();
            }
        });
        match ready_rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Ok((pid, cookie)) => Ok(Self {
                pid,
                cookie,
                release: Some(release),
                handle: Some(handle),
            }),
            Err(error) => {
                handle.join().unwrap();
                Err(error)
            }
        }
    }
}

impl Drop for KernelDonor {
    fn drop(&mut self) {
        drop(self.release.take());
        self.handle.take().unwrap().join().unwrap();
    }
}

#[test]
fn kernel_thread_scope_adoption() {
    let first = match KernelDonor::new() {
        Ok(donor) => donor,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL) | Some(libc::ENODEV)
            ) =>
        {
            eprintln!("Core scheduling unavailable: positive kernel adoption not exercised");
            let error = thread::spawn(|| {
                // SAFETY: gettid has no preconditions.
                let donor = CoreSchedulingPid::new(unsafe { libc::gettid() }).unwrap();
                adopt_core_scheduling_cookie(donor).unwrap_err()
            })
            .join()
            .unwrap();
            assert!(matches!(
                errno(&error),
                Some(libc::EINVAL) | Some(libc::ENODEV)
            ));
            return;
        }
        Err(error) => panic!("Unexpected core scheduling capability error: {error}"),
    };
    let control = core_scheduling_cookie_raw().unwrap();
    let second = KernelDonor::new().unwrap();
    assert_ne!(first.cookie, second.cookie);
    for donor in [&first, &first, &second] {
        let pid = donor.pid;
        assert_eq!(
            thread::spawn(move || adopt_core_scheduling_cookie(pid).unwrap())
                .join()
                .unwrap(),
            donor.cookie
        );
    }
    assert_eq!(core_scheduling_cookie_raw().unwrap(), control);
    assert_eq!(
        thread::spawn(core_scheduling_cookie_raw)
            .join()
            .unwrap()
            .unwrap(),
        control
    );

    #[cfg(feature = "kvm")]
    {
        let pid = first.pid;
        let vmm_filter = get_seccomp_filter(
            &SeccompAction::Trap,
            Thread::Vmm,
            Some(hypervisor::HypervisorType::Kvm),
        )
        .unwrap();
        let vcpu_filter = get_seccomp_filter(
            &SeccompAction::Trap,
            Thread::Vcpu,
            Some(hypervisor::HypervisorType::Kvm),
        )
        .unwrap();
        thread::spawn(move || {
            apply_filter(&vmm_filter).unwrap();
            initialize_vcpu_thread(
                0,
                None,
                CoreScheduling::Pid,
                Some(pid),
                &AtomicI32::new(0),
                &Startup::default(),
                &vcpu_filter,
            )
            .unwrap();
        })
        .join()
        .unwrap();
    }

    let dead = second.pid;
    drop(second);
    let error = thread::spawn(move || adopt_core_scheduling_cookie(dead).unwrap_err())
        .join()
        .unwrap();
    assert_eq!(errno(&error), Some(libc::ESRCH));
}

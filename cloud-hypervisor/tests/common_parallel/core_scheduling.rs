// SPDX-License-Identifier: Apache-2.0

//! Requires the normal privileged guest integration environment.

use std::collections::BTreeMap;
use std::io;
use std::process::Output;
use std::sync::mpsc::{self, Sender};

use super::*;

const PR_SCHED_CORE: libc::c_int = 62;

fn cookie(tid: libc::pid_t) -> io::Result<u64> {
    let tid =
        libc::c_ulong::try_from(tid).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut cookie = 0u64;
    // SAFETY: GET, thread scope, a checked PID/TID and valid output storage.
    let ret = unsafe {
        libc::prctl(
            PR_SCHED_CORE,
            0 as libc::c_ulong,
            tid,
            0 as libc::c_ulong,
            &raw mut cookie,
        )
    };
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(cookie)
    }
}

struct Donor {
    tid: libc::pid_t,
    cookie: u64,
    release: Option<Sender<()>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Donor {
    fn new() -> Option<Self> {
        let (ready, receive) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let handle = thread::spawn(move || {
            // SAFETY: CREATE on the current thread only, with no output buffer.
            let ret = unsafe {
                libc::prctl(
                    PR_SCHED_CORE,
                    1 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                )
            };
            if ret == -1 {
                ready.send(Err(io::Error::last_os_error())).unwrap();
                return;
            }
            // SAFETY: gettid/getpid have no preconditions.
            let tid = unsafe { libc::gettid() };
            // SAFETY: getpid has no preconditions.
            assert_ne!(tid, unsafe { libc::getpid() });
            let cookie = cookie(0).expect("GET after successful CREATE");
            assert_ne!(cookie, 0);
            ready.send(Ok((tid, cookie))).unwrap();
            let _ = wait.recv();
        });
        match receive.recv_timeout(Duration::from_secs(10)).unwrap() {
            Ok((tid, cookie)) => Some(Self {
                tid,
                cookie,
                release: Some(release),
                handle: Some(handle),
            }),
            Err(error) => {
                handle.join().unwrap();
                assert!(
                    matches!(
                        error.raw_os_error(),
                        Some(libc::EINVAL) | Some(libc::ENODEV)
                    ),
                    "Unexpected capability failure: {error}"
                );
                eprintln!("Core scheduling unavailable; positive guest adoption not exercised");
                None
            }
        }
    }
}

impl Drop for Donor {
    fn drop(&mut self) {
        drop(self.release.take());
        self.handle.take().unwrap().join().unwrap();
    }
}

struct Process(Option<Child>);

impl Process {
    fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    fn output(mut self) -> Output {
        assert!(
            self.0
                .as_mut()
                .unwrap()
                .wait_timeout(Duration::from_secs(60))
                .unwrap()
                .is_some(),
            "Lifecycle command or failed startup hung"
        );
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            kill_child(&mut child);
            let output = child.wait_with_output().unwrap();
            if thread::panicking() {
                eprintln!("{}", String::from_utf8_lossy(&output.stderr));
            }
        }
    }
}

fn request_process(socket: &str, operation: &str, argument: Option<&str>) -> Process {
    let mut command = Command::new(clh_command("ch-remote"));
    command.args([&format!("--api-socket={socket}"), operation]);
    if let Some(argument) = argument {
        command.arg(argument);
    }
    Process(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ))
}

fn request(socket: &str, operation: &str, argument: Option<&str>) -> Output {
    request_process(socket, operation, argument).output()
}

fn success(socket: &str, operation: &str, argument: Option<&str>) {
    let output = request(socket, operation, argument);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn wait_api(socket: &str) {
    assert!(wait_until(Duration::from_secs(10), || {
        request(socket, "ping", None).status.success()
    }));
}

fn vcpu_cookies(pid: u32) -> io::Result<BTreeMap<u32, u64>> {
    let mut cookies = BTreeMap::new();
    for entry in fs::read_dir(format!("/proc/{pid}/task"))? {
        let entry = entry?;
        let name = match fs::read_to_string(entry.path().join("comm")) {
            Ok(name) => name,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(id) = name.trim().strip_prefix("vcpu")
            && let Ok(id) = id.parse::<u32>()
        {
            let tid = entry
                .file_name()
                .to_string_lossy()
                .parse::<libc::pid_t>()
                .unwrap();
            match cookie(tid) {
                Ok(cookie) => {
                    cookies.insert(id, cookie);
                }
                // CPU ejection can finish between enumerating a TID and GET.
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(cookies)
}

fn assert_group(process: &Process, count: usize, donor_cookie: u64) {
    assert_ne!(donor_cookie, 0);
    let cookies = vcpu_cookies(process.id()).unwrap();
    assert_eq!(cookies.len(), count);
    assert!(cookies.values().all(|cookie| *cookie == donor_cookie));
}

fn boot(guest: &Guest, socket: &str, donor: &Donor) -> Process {
    Process(Some(
        GuestCommand::new(guest)
            .args(["--cpus", "boot=2,max=3,core_scheduling=pid"])
            .args(["--core-scheduling-pid", &donor.tid.to_string()])
            .default_memory()
            .default_kernel_cmdline()
            .default_disks()
            .default_net()
            .args(["--api-socket", socket])
            .capture_output()
            .spawn()
            .unwrap(),
    ))
}

fn regular_guest() -> Guest {
    let disk = UbuntuDiskConfig::new(JAMMY_IMAGE_NAME.to_string());
    GuestFactory::new_regular_guest_factory().create_guest(Box::new(disk))
}

#[test]
#[cfg(all(target_arch = "x86_64", not(feature = "mshv")))]
fn test_pid_core_scheduling_sharing_and_hotplug() {
    let Some(donor) = Donor::new() else {
        return;
    };
    let other = Donor::new().unwrap();
    assert_ne!(donor.cookie, other.cookie);
    let guest1 = regular_guest();
    let guest2 = regular_guest();
    let guest3 = regular_guest();
    let socket1 = temp_api_path(&guest1.tmp_dir);
    let socket2 = temp_api_path(&guest2.tmp_dir);
    let socket3 = temp_api_path(&guest3.tmp_dir);
    let vm1 = boot(&guest1, &socket1, &donor);
    let vm2 = boot(&guest2, &socket2, &donor);
    let vm3 = boot(&guest3, &socket3, &other);
    guest1.wait_vm_boot().unwrap();
    guest2.wait_vm_boot().unwrap();
    guest3.wait_vm_boot().unwrap();
    assert_group(&vm1, 2, donor.cookie);
    assert_group(&vm2, 2, donor.cookie);
    assert_group(&vm3, 2, other.cookie);

    success(&socket1, "resize", Some("--cpus=3"));
    assert_group(&vm1, 3, donor.cookie);
    success(&socket3, "reboot", None);
    assert_group(&vm3, 2, other.cookie);
    guest1
        .ssh_command("echo 1 | sudo tee /sys/bus/cpu/devices/cpu2/online")
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        guest1.get_cpu_count().unwrap() == 3
    }));
    success(&socket1, "resize", Some("--cpus=2"));
    assert!(wait_until(Duration::from_secs(20), || {
        vcpu_cookies(vm1.id()).is_ok_and(|cookies| cookies.len() == 2)
    }));
    success(&socket1, "resize", Some("--cpus=3"));
    assert_group(&vm1, 3, donor.cookie);
    let expected = donor.cookie;
    drop(donor);
    assert!(
        !request(&socket2, "resize", Some("--cpus=3"))
            .status
            .success()
    );
    assert_group(&vm2, 2, expected);
    assert_group(&vm1, 3, expected);
    guest2.wait_for_ssh(Duration::from_secs(20)).unwrap();
}

#[test]
fn test_pid_core_scheduling_failures_are_synchronous() {
    let guest = regular_guest();
    let mut config: serde_json::Value = serde_json::from_str(&guest.api_create_body()).unwrap();
    config["cpus"]["core_scheduling"] = serde_json::json!("Pid");
    config["cpus"]["boot_vcpus"] = serde_json::json!(2);
    config["cpus"]["max_vcpus"] = serde_json::json!(2);
    let path = guest.tmp_dir.as_path().join("pid-config.json");
    fs::write(&path, config.to_string()).unwrap();
    for (index, donor) in [None, Some("2147483647")].into_iter().enumerate() {
        let socket = format!("{}.{index}", temp_api_path(&guest.tmp_dir));
        let mut command = GuestCommand::new(&guest);
        command.args(["--api-socket", &socket]).capture_output();
        if let Some(donor) = donor {
            command.args(["--core-scheduling-pid", donor]);
        }
        let vm = Process(Some(command.spawn().unwrap()));
        wait_api(&socket);
        let create = request(&socket, "create", Some(path.to_str().unwrap()));
        if donor.is_none() {
            assert!(!create.status.success());
            assert!(String::from_utf8_lossy(&create.stderr).contains("--core-scheduling-pid"));
        } else {
            assert!(
                create.status.success(),
                "{}",
                String::from_utf8_lossy(&create.stderr)
            );
            let boot = request(&socket, "boot", None);
            assert!(!boot.status.success());
            assert!(String::from_utf8_lossy(&boot.stderr).contains("2147483647"));
            assert!(vcpu_cookies(vm.id()).unwrap().is_empty());
        }
        drop(vm);
    }

    let child = GuestCommand::new(&guest)
        .args(["--cpus", "boot=2,core_scheduling=pid"])
        .args(["--core-scheduling-pid=2147483647"])
        .default_memory()
        .default_kernel_cmdline()
        .capture_output()
        .spawn()
        .unwrap();
    let output = Process(Some(child)).output();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("2147483647"));
}

#[test]
#[cfg(all(target_arch = "x86_64", not(feature = "mshv")))]
fn test_pid_core_scheduling_destination_local_options() {
    let Some(source_donor) = Donor::new() else {
        return;
    };
    let destination_donor = Donor::new().unwrap();
    let guest = regular_guest();
    let source_socket = temp_api_path(&guest.tmp_dir);
    let source = boot(&guest, &source_socket, &source_donor);
    guest.wait_vm_boot().unwrap();
    let snapshot_dir = guest.tmp_dir.as_path().join("pid-snapshot");
    fs::create_dir(&snapshot_dir).unwrap();
    let url = format!("file://{}", snapshot_dir.display());
    success(&source_socket, "pause", None);
    success(&source_socket, "snapshot", Some(&url));
    drop(source);

    let restore_socket = format!("{source_socket}.restore");
    let restore_params = format!("source_url={url}");
    let missing = Process(Some(
        GuestCommand::new(&guest)
            .args(["--restore", &restore_params])
            .capture_output()
            .spawn()
            .unwrap(),
    ))
    .output();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--core-scheduling-pid"));
    let restored = Process(Some(
        GuestCommand::new(&guest)
            .args(["--restore", &restore_params])
            .args(["--api-socket", &restore_socket])
            .args(["--core-scheduling-pid", &destination_donor.tid.to_string()])
            .capture_output()
            .spawn()
            .unwrap(),
    ));
    // Ping only confirms API availability, which precedes the CLI restore.
    // A Paused VM is published only after restored vCPUs have initialized.
    assert!(wait_until(Duration::from_secs(30), || {
        let info = request(&restore_socket, "info", None);
        info.status.success()
            && serde_json::from_slice::<serde_json::Value>(&info.stdout)
                .is_ok_and(|info| info["state"] == "Paused")
    }));
    assert_group(&restored, 2, destination_donor.cookie);
    success(&restore_socket, "resume", None);
    guest.wait_for_ssh(Duration::from_secs(30)).unwrap();

    for (index, donor) in [None, Some(&source_donor)].into_iter().enumerate() {
        let destination_socket = format!("{source_socket}.destination{index}");
        let migration_socket = guest
            .tmp_dir
            .as_path()
            .join(format!("pid-migration{index}.sock"));
        let mut command = GuestCommand::new(&guest);
        command
            .args(["--api-socket", &destination_socket])
            .capture_output();
        if let Some(donor) = donor {
            command.args(["--core-scheduling-pid", &donor.tid.to_string()]);
        }
        let destination = Process(Some(command.spawn().unwrap()));
        wait_api(&destination_socket);
        let receive = request_process(
            &destination_socket,
            "receive-migration",
            Some(&format!("receiver_url=unix:{}", migration_socket.display())),
        );
        assert!(wait_until(Duration::from_secs(10), || {
            migration_socket.exists()
        }));
        let sent = request(
            &restore_socket,
            "send-migration",
            Some(&format!(
                "destination_url=unix:{}",
                migration_socket.display()
            )),
        );
        let received = receive.output();
        if donor.is_none() {
            assert!(!received.status.success());
            assert!(String::from_utf8_lossy(&received.stderr).contains("--core-scheduling-pid"));
            assert!(vcpu_cookies(destination.id()).unwrap().is_empty());
            assert_group(&restored, 2, destination_donor.cookie);
            assert!(wait_until(Duration::from_secs(30), || {
                let info = request(&restore_socket, "info", None);
                info.status.success()
                    && serde_json::from_slice::<serde_json::Value>(&info.stdout)
                        .is_ok_and(|info| info["state"] == "Running")
            }));
        } else {
            assert!(
                sent.status.success(),
                "{}",
                String::from_utf8_lossy(&sent.stderr)
            );
            assert!(
                received.status.success(),
                "{}",
                String::from_utf8_lossy(&received.stderr)
            );
            assert_group(&destination, 2, source_donor.cookie);
            guest.wait_for_ssh(Duration::from_secs(30)).unwrap();
        }
        drop(destination);
    }
}

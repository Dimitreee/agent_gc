//! Notice the moment a process exits: kqueue on macOS, pidfd on Linux.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;

pub struct ExitWatcher {
    imp: imp::Imp,
    /// Exits noticed outside `wait`: found while (re)registering.
    pending: Vec<u32>,
    /// Pids registered with the kernel right now.
    watching: HashSet<u32>,
    /// Pids already reported as exited; not reported again while they are
    /// still listed (a zombie nobody reaped).
    reported: HashSet<u32>,
}

impl ExitWatcher {
    pub fn new() -> Result<ExitWatcher> {
        Ok(ExitWatcher {
            imp: imp::Imp::new()?,
            pending: vec![],
            watching: HashSet::new(),
            reported: HashSet::new(),
        })
    }

    /// Watch exactly these pids from now on. A pid that is already gone, or
    /// a watched pid that is no longer listed, counts as an exit (its exit
    /// event may have been dropped with the registration).
    pub fn set(&mut self, pids: &[u32]) {
        let listed: HashSet<u32> = pids.iter().copied().collect();
        self.reported.retain(|p| listed.contains(p));
        let want: HashSet<u32> = listed.difference(&self.reported).copied().collect();
        let dropped: Vec<u32> = self.watching.difference(&listed).copied().collect();
        self.pending.extend(dropped);
        let gone = self.imp.set(&want);
        self.watching = want.into_iter().filter(|p| !gone.contains(p)).collect();
        self.pending.extend(gone);
    }

    /// Wait up to `timeout`; returns the pids that exited.
    pub fn wait(&mut self, timeout: Duration) -> Vec<u32> {
        let mut out = std::mem::take(&mut self.pending);
        if out.is_empty() {
            out = self.imp.wait(timeout);
        }
        out.retain(|p| !self.reported.contains(p));
        for p in &out {
            self.watching.remove(p);
            self.reported.insert(*p);
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::collections::HashSet;

    pub struct Imp {
        kq: libc::c_int,
        pids: HashSet<u32>,
    }

    impl Drop for Imp {
        fn drop(&mut self) {
            unsafe { libc::close(self.kq) };
        }
    }

    fn change(kq: libc::c_int, pid: u32, flags: u16) -> bool {
        let ev = libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0 }
    }

    impl Imp {
        pub fn new() -> Result<Imp> {
            let kq = unsafe { libc::kqueue() };
            anyhow::ensure!(kq >= 0, "kqueue failed");
            Ok(Imp {
                kq,
                pids: HashSet::new(),
            })
        }

        pub fn set(&mut self, want: &HashSet<u32>) -> Vec<u32> {
            for pid in self.pids.difference(want) {
                change(self.kq, *pid, libc::EV_DELETE);
            }
            let mut gone = vec![];
            for pid in want.difference(&self.pids.clone()) {
                if change(self.kq, *pid, libc::EV_ADD | libc::EV_ONESHOT) {
                    self.pids.insert(*pid);
                } else {
                    gone.push(*pid);
                }
            }
            self.pids.retain(|p| want.contains(p));
            gone
        }

        pub fn wait(&mut self, timeout: Duration) -> Vec<u32> {
            let ts = libc::timespec {
                tv_sec: timeout.as_secs() as libc::time_t,
                tv_nsec: timeout.subsec_nanos() as libc::c_long,
            };
            let mut evs: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
            let n = unsafe {
                libc::kevent(
                    self.kq,
                    std::ptr::null(),
                    0,
                    evs.as_mut_ptr(),
                    evs.len() as libc::c_int,
                    &ts,
                )
            };
            let out: Vec<u32> = evs[..n.max(0) as usize]
                .iter()
                .filter(|e| e.filter == libc::EVFILT_PROC)
                .map(|e| e.ident as u32)
                .collect();
            for p in &out {
                self.pids.remove(p);
            }
            out
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::collections::{HashMap, HashSet};

    pub struct Imp {
        fds: HashMap<u32, libc::c_int>,
    }

    impl Drop for Imp {
        fn drop(&mut self) {
            for fd in self.fds.values() {
                unsafe { libc::close(*fd) };
            }
        }
    }

    impl Imp {
        pub fn new() -> Result<Imp> {
            Ok(Imp {
                fds: HashMap::new(),
            })
        }

        pub fn set(&mut self, want: &HashSet<u32>) -> Vec<u32> {
            self.fds.retain(|pid, fd| {
                let keep = want.contains(pid);
                if !keep {
                    unsafe { libc::close(*fd) };
                }
                keep
            });
            let mut gone = vec![];
            for pid in want {
                if self.fds.contains_key(pid) {
                    continue;
                }
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, *pid as libc::pid_t, 0) };
                if fd >= 0 {
                    self.fds.insert(*pid, fd as libc::c_int);
                } else {
                    gone.push(*pid);
                }
            }
            gone
        }

        pub fn wait(&mut self, timeout: Duration) -> Vec<u32> {
            if self.fds.is_empty() {
                std::thread::sleep(timeout);
                return vec![];
            }
            let order: Vec<u32> = self.fds.keys().copied().collect();
            let mut polls: Vec<libc::pollfd> = order
                .iter()
                .map(|p| libc::pollfd {
                    fd: self.fds[p],
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
            let n = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, ms) };
            if n <= 0 {
                return vec![];
            }
            let out: Vec<u32> = order
                .iter()
                .zip(&polls)
                .filter(|(_, p)| p.revents != 0)
                .map(|(pid, _)| *pid)
                .collect();
            for p in &out {
                if let Some(fd) = self.fds.remove(p) {
                    unsafe { libc::close(fd) };
                }
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_is_noticed() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut w = ExitWatcher::new().unwrap();
        w.set(&[pid]);
        assert!(w.wait(Duration::from_millis(100)).is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
        let mut seen = vec![];
        for _ in 0..20 {
            seen.extend(w.wait(Duration::from_millis(100)));
            if !seen.is_empty() {
                break;
            }
        }
        assert_eq!(seen, [pid]);
    }

    #[test]
    fn pid_dropped_from_the_list_counts_as_exit() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut w = ExitWatcher::new().unwrap();
        w.set(&[pid]);
        // It exits while a collection runs; the next list no longer has it.
        child.kill().unwrap();
        child.wait().unwrap();
        w.set(&[]);
        assert_eq!(w.wait(Duration::from_millis(10)), [pid]);
        assert!(w.wait(Duration::from_millis(10)).is_empty());
    }

    #[test]
    fn a_listed_dead_pid_is_reported_once() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        child.kill().unwrap();
        child.wait().unwrap();
        let mut w = ExitWatcher::new().unwrap();
        w.set(&[pid]);
        assert_eq!(w.wait(Duration::from_millis(10)), [pid]);
        // Still listed (a zombie nobody reaped): not reported again.
        w.set(&[pid]);
        assert!(w.wait(Duration::from_millis(10)).is_empty());
    }

    #[test]
    fn vanished_pid_counts_as_exit() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        child.kill().unwrap();
        child.wait().unwrap();
        let mut w = ExitWatcher::new().unwrap();
        w.set(&[pid]);
        assert_eq!(w.wait(Duration::from_millis(10)), [pid]);
    }
}

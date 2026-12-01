//! A child process for tests that can never outlive or hang the test run:
//! no inherited stdout/stderr (a stopped child holding the pipe keeps CI
//! waiting forever), and killed on drop even when the test panics.

use std::ops::{Deref, DerefMut};
use std::process::{Child, Command, Stdio};

pub struct TestChild(Child);

/// `sleep 30`, detached from the test's output.
pub fn sleep() -> TestChild {
    TestChild(
        Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

impl Deref for TestChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for TestChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGCONT) };
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

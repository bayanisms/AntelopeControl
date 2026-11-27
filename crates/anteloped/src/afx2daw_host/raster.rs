//! Bounded bridge to the headless system-font renderer. No GUI or device I/O.
use ac_device::afx2daw_image::{decode_image, IMAGE_MEMORY_BYTES};
use serde_json::Value;
use std::{
    io::{Read, Write},
    os::fd::AsRawFd,
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

pub struct Rasterizer {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    failed: bool,
}
impl Rasterizer {
    pub fn spawn(path: &Path) -> Result<Self, String> {
        let mut child = Command::new(path)
            .env_remove(ac_device::LIVE_HID_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| e.to_string())?;
        let input = child.stdin.take().ok_or("renderer input unavailable")?;
        let output = child.stdout.take().ok_or("renderer output unavailable")?;
        for fd in [input.as_raw_fd(), output.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err("renderer pipes cannot be made nonblocking".into());
            }
        }
        Ok(Self {
            child,
            input,
            output,
            failed: false,
        })
    }
    pub fn render(&mut self, display: &Value, timeout: Duration) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("renderer is stopped after an earlier failure".into());
        }
        let result = self.render_inner(display, timeout);
        if result.is_err() {
            self.failed = true;
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        result
    }
    fn render_inner(&mut self, display: &Value, timeout: Duration) -> Result<Vec<u8>, String> {
        if timeout.is_zero() || timeout > Duration::from_secs(2) {
            return Err("invalid renderer deadline".into());
        }
        let w = display["width"].as_u64().ok_or("invalid frame width")?;
        let h = display["height"].as_u64().ok_or("invalid frame height")?;
        let bytes = w
            .checked_mul(h)
            .and_then(|v| v.checked_mul(4))
            .filter(|n| *n > 0 && *n <= IMAGE_MEMORY_BYTES as u64 - 8)
            .ok_or("rendered image exceeds shared mapping")? as usize;
        let mut request = serde_json::to_vec(display).map_err(|e| e.to_string())?;
        if request.len() > 1048576 {
            return Err("display list exceeds 1MiB".into());
        }
        request.push(b'\n');
        let deadline = Instant::now() + timeout;
        let mut extra = [0; 1];
        match self.output.read(&mut extra) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok(0) => return Err("renderer exited".into()),
            _ => return Err("renderer produced unsolicited bytes".into()),
        }
        let mut at = 0;
        while at < request.len() {
            wait(self.input.as_raw_fd(), libc::POLLOUT, deadline)?;
            match self.input.write(&request[at..]) {
                Ok(0) => return Err("renderer input closed".into()),
                Ok(n) => at += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        let mut frame = vec![0; bytes + 8];
        at = 0;
        while at < frame.len() {
            wait(self.output.as_raw_fd(), libc::POLLIN, deadline)?;
            match self.output.read(&mut frame[at..]) {
                Ok(0) => return Err("renderer returned an incomplete frame".into()),
                Ok(n) => at += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        let image = decode_image(&frame).map_err(|e| e.to_string())?;
        if u64::from(image.width) != w || u64::from(image.height) != h {
            return Err("renderer dimensions differ from request".into());
        }
        match self.output.read(&mut extra) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok(0) => {}
            _ => return Err("renderer returned trailing data".into()),
        }
        Ok(frame)
    }
}
impl Drop for Rasterizer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn wait(fd: libc::c_int, event: libc::c_short, deadline: Instant) -> Result<(), String> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err("renderer deadline reached".into());
        }
        let mut p = libc::pollfd {
            fd,
            events: event,
            revents: 0,
        };
        let timeout = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, 100) as i32;
        let n = unsafe { libc::poll(&mut p, 1, timeout) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.to_string());
        }
        if n > 0 {
            if p.revents & event != 0 {
                return Ok(());
            }
            if p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err("renderer pipe closed".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "ac-raster-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
        fn script(&self, body: &str) -> std::path::PathBuf {
            let p = self.0.join("renderer");
            fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            p
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn display() -> Value {
        json!({"width":2,"height":1,"ops":[]})
    }
    #[test]
    fn blocked_render_has_an_absolute_deadline_and_child_is_reaped() {
        let t = Temp::new();
        let path = t.script("exec /bin/sleep 5");
        let mut r = Rasterizer::spawn(&path).unwrap();
        let now = Instant::now();
        assert!(r
            .render(&display(), Duration::from_millis(50))
            .unwrap_err()
            .contains("deadline"));
        assert!(now.elapsed() < Duration::from_secs(1));
        assert!(r.child.try_wait().unwrap().is_some());
        assert!(r
            .render(&display(), Duration::from_secs(1))
            .unwrap_err()
            .contains("earlier failure"));
    }
    #[test]
    fn malformed_short_dimensions_and_trailing_bytes_quarantine_the_helper() {
        for data in [
            vec![0; 4],
            vec![0; 16],
            ac_device::afx2daw_image::encode_image(1, 2, &[0; 8]).unwrap(),
            {
                let mut v = ac_device::afx2daw_image::encode_image(2, 1, &[0; 8]).unwrap();
                v.push(99);
                v
            },
        ] {
            let t = Temp::new();
            fs::write(t.0.join("frame"), data).unwrap();
            let path = t.script(&format!(
                "read request\n/bin/cat '{}'",
                t.0.join("frame").display()
            ));
            let mut r = Rasterizer::spawn(&path).unwrap();
            assert!(r.render(&display(), Duration::from_secs(1)).is_err());
            assert!(r.child.try_wait().unwrap().is_some());
        }
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn real_system_renderer_persists_and_emits_correct_top_left_premultiplied_bgra() {
        let binary =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/ac-afx2daw-renderer");
        assert!(
            binary.is_file(),
            "run tools/prepare_afx2daw_renderer.py first"
        );
        let mut r = Rasterizer::spawn(&binary).unwrap();
        for color in [[255, 0, 0], [0, 255, 0]] {
            let bytes=r.render(&json!({"width":10,"height":6,"ops":[{"kind":"rect","x":0,"y":0,"w":10,"h":6,"color":[0,0,0]},{"kind":"rect","x":2,"y":1,"w":3,"h":2,"color":color}]}),Duration::from_secs(2)).unwrap();
            let frame = decode_image(&bytes).unwrap();
            assert_eq!((frame.width, frame.height), (10, 6));
            for y in 0..6 {
                for x in 0..10 {
                    let pixel = &frame.pixels[(y * 10 + x) * 4..(y * 10 + x + 1) * 4];
                    let expected = if (2..5).contains(&x) && (1..3).contains(&y) {
                        [color[2], color[1], color[0], 255]
                    } else {
                        [0, 0, 0, 255]
                    };
                    assert_eq!(pixel, expected);
                }
            }
        }
    }
}

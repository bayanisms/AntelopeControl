//! Private synthetic pixel publisher, not the stock plugin or a renderer.
#[cfg(unix)]
mod fixture {
    use ac_device::afx2daw_image::{
        decode_image, ImageNames, ImagePublisher, IMAGE_HEADER_BYTES, IMAGE_MEMORY_BYTES,
    };
    use anyhow::{bail, Context, Result};
    use clap::Parser;
    use serde_json::json;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    static CANCELLED: AtomicBool = AtomicBool::new(false);
    extern "C" fn stop(_: libc::c_int) {
        CANCELLED.store(true, Ordering::Release);
    }
    #[derive(Parser)]
    struct Args {
        #[arg(long)]
        frame: PathBuf,
        /// Unique private suffix, 1..8 ASCII letters/digits.
        #[arg(long)]
        nonce: String,
        #[arg(long, default_value_t = 3000)]
        budget_ms: u64,
    }

    fn command(deadline: Instant) -> Result<u8> {
        loop {
            if CANCELLED.load(Ordering::Acquire) {
                bail!("image fixture cancelled");
            }
            if Instant::now() >= deadline {
                bail!("image fixture deadline elapsed");
            }
            let mut fd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            let result = unsafe { libc::poll(&mut fd, 1, 20) };
            if result < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            if result == 0 {
                continue;
            }
            if CANCELLED.load(Ordering::Acquire) {
                bail!("image fixture cancelled");
            }
            if fd.revents & libc::POLLIN != 0 {
                let mut byte = [0];
                // Poll the same unbuffered descriptor we read. Stdin's global
                // BufReader can otherwise hide queued commands from poll.
                let count = unsafe { libc::read(0, byte.as_mut_ptr().cast(), 1) };
                if count == 1 {
                    return Ok(byte[0]);
                }
                if count == 0 {
                    bail!("image fixture input closed");
                }
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            if fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                bail!("image fixture input closed");
            }
        }
    }

    pub fn run() -> Result<()> {
        let args = Args::parse();
        if std::env::var_os(ac_device::LIVE_HID_ENV).is_some() {
            bail!("remove AC_LIVE_HID for this offline-only fixture");
        }
        if !(100..=5000).contains(&args.budget_ms)
            || args.nonce.is_empty()
            || args.nonce.len() > 8
            || !args.nonce.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            bail!("invalid image fixture budget or private nonce");
        }
        let mut encoded = Vec::new();
        File::open(args.frame)?
            .take(IMAGE_MEMORY_BYTES as u64 + 1)
            .read_to_end(&mut encoded)?;
        let image = decode_image(&encoded)?;
        if encoded.len() != IMAGE_HEADER_BYTES + image.pixels.len() {
            bail!("fixture needs exactly one encoded image");
        }
        unsafe {
            libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
        }
        let names = ImageNames {
            memory: format!("/acafi_{}_{}", std::process::id(), args.nonce),
            semaphore: format!("/acafs_{}_{}", std::process::id(), args.nonce),
        };
        let mut publisher =
            ImagePublisher::create(&names).context("create private image publisher")?;
        println!(
            "{}",
            json!({"ready":true,"memory":names.memory,"semaphore":names.semaphore,"mapping_bytes":IMAGE_MEMORY_BYTES,
            "width":image.width,"height":image.height,"framed_bytes":encoded.len(),"hardware_io":false,"global_stock_objects":false,"synthetic_pixels":true,"gui_started":false})
        );
        std::io::stdout().flush()?;
        let deadline = Instant::now() + Duration::from_millis(args.budget_ms);
        let mut count = 0;
        loop {
            match command(deadline)? {
                b'P' => {
                    if count >= 32 {
                        bail!("image fixture publication cap reached");
                    }
                    publisher.publish(&encoded)?;
                    count += 1;
                    println!("{}", json!({"published":count}));
                    std::io::stdout().flush()?;
                }
                b'Q' => break,
                _ => bail!("fixture command must be P or Q"),
            }
        }
        drop(publisher);
        println!(
            "{}",
            json!({"verdict":"PRIVATE_IMAGE_FIXTURE_PASSED","publications":count,"hardware_io":false,"synthetic_pixels":true})
        );
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        fixture::run()
    }
    #[cfg(not(unix))]
    {
        anyhow::bail!("the stock POSIX image fixture requires a Unix host")
    }
}

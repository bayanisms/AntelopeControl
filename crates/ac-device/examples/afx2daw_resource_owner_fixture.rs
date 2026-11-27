//! Private process-lifetime fixture; refuses HID authority and global names.
use ac_device::afx2daw_resource_owner::{self as owner, Client, Scope};
use serde_json::json;
use std::{
    io::{self, BufRead, Write},
    os::fd::{FromRawFd, OwnedFd},
    os::unix::net::UnixStream,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os(ac_device::LIVE_HID_ENV).is_some() {
        return Err("offline resource fixture refuses live HID authority".into());
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 3 {
        return Err(
            "usage: fixture --resource-owner|--hold|--hold-all PRIVATE_DIRECTORY NAMESPACE".into(),
        );
    }
    let scope = Scope::private(Path::new(&args[1]), &args[2])?;
    match args[0].as_str() {
        "--resource-owner" => owner::serve(unsafe { UnixStream::from_raw_fd(0) }, scope)?,
        "--hold" | "--hold-all" => {
            let (parent, child_socket) = UnixStream::pair()?;
            let mut child = Command::new(std::env::current_exe()?)
                .arg("--resource-owner")
                .args(&args[1..])
                .env_remove(ac_device::LIVE_HID_ENV)
                .stdin(Stdio::from(OwnedFd::from(child_socket)))
                .stdout(Stdio::null())
                .spawn()?;
            let mut client = Client::new(parent)?;
            let mut resources = vec![client.command(owner::CONTROL, 0, &[])?["resource"].clone()];
            for master in 4..=if args[0] == "--hold-all" { 35 } else { 4 } {
                for op in [owner::TUNNEL, owner::IMAGE] {
                    resources.push(client.command(op, 0, &[master])?["resource"].clone());
                }
            }
            let frame =
                ac_device::afx2daw_image::encode_image(2, 1, &[1, 2, 3, 255, 4, 5, 6, 255])?;
            let id = resources[2]["id"].as_u64().ok_or("missing resource ID")? as u32;
            client.command(owner::PUBLISH, id, &frame)?;
            println!(
                "{}",
                json!({"ready":true,"parent_pid":std::process::id(),"owner_pid":child.id(),
                "resources":resources,"hardware_io":false,"global_stock_endpoint_created":false,"native_gui_executed":false})
            );
            io::stdout().flush()?;
            for line in io::stdin().lock().lines() {
                match line?.as_str() {
                    "status" => {
                        println!("{}", client.command(owner::STATUS, 0, &[])?);
                        io::stdout().flush()?;
                    }
                    "stop" => break,
                    _ => return Err("unsupported fixture command".into()),
                }
            }
            drop(client);
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                if let Some(status) = child.try_wait()? {
                    if !status.success() {
                        return Err("resource helper failed".into());
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    child.kill()?;
                    child.wait()?;
                    return Err("resource helper did not close after parent EOF".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("{}", json!({"owner_reaped":true,"hardware_io":false}));
        }
        _ => return Err("unsupported fixture mode".into()),
    }
    Ok(())
}

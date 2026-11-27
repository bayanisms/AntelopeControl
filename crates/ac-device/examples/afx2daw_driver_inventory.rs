//! Read-only platform inventory; no user client, stream, HID or global IPC.
fn main() {
    println!("{}", ac_device::afx2daw_driver::inventory());
}

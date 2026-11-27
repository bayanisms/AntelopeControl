//! Stock macOS image envelope and owned POSIX image/notification primitives.
//! No GUI, renderer, AFX allocation, audio stream or HID I/O is started here.
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::NonNull;

pub const IMAGE_MEMORY_BYTES: usize = 4 * 1024 * 1024;
pub const IMAGE_HEADER_BYTES: usize = 8;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn image_bytes(width: u32, height: u32) -> io::Result<usize> {
    if width == 0 || height == 0 {
        return Err(invalid("image dimensions must be positive"));
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(4))
        .filter(|v| *v <= IMAGE_MEMORY_BYTES - IMAGE_HEADER_BYTES)
        .ok_or_else(|| invalid("image exceeds the stock 4 MiB mapping"))?;
    Ok(bytes)
}

/// The supplied bytes must already be Qt's ARGB32_Premultiplied representation
/// on the little-endian stock platform. This function performs no conversion.
pub fn encode_image(width: u32, height: u32, pixels: &[u8]) -> io::Result<Vec<u8>> {
    if pixels.len() != image_bytes(width, height)? {
        return Err(invalid("image byte count does not match dimensions"));
    }
    let mut result = Vec::with_capacity(IMAGE_HEADER_BYTES + pixels.len());
    result.extend_from_slice(&width.to_le_bytes());
    result.extend_from_slice(&height.to_le_bytes());
    result.extend_from_slice(pixels);
    Ok(result)
}

pub struct ImageView<'a> {
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u8],
}

/// A shared block can retain an opaque tail from an older, larger image. Only
/// the bounded prefix described by the first eight bytes belongs to this frame.
pub fn decode_image(bytes: &[u8]) -> io::Result<ImageView<'_>> {
    if bytes.len() < IMAGE_HEADER_BYTES || bytes.len() > IMAGE_MEMORY_BYTES {
        return Err(invalid("invalid image envelope length"));
    }
    let width = u32::from_le_bytes(bytes[..4].try_into().expect("header"));
    let height = u32::from_le_bytes(bytes[4..8].try_into().expect("header"));
    let end = IMAGE_HEADER_BYTES + image_bytes(width, height)?;
    if end > bytes.len() {
        return Err(invalid("truncated image pixels"));
    }
    Ok(ImageView {
        width,
        height,
        pixels: &bytes[8..end],
    })
}

/// Names are data, not authority to allocate an AFX strip. The caller must own
/// the associated lifecycle before selecting the fixed stock names.
pub struct ImageNames {
    pub memory: String,
    pub semaphore: String,
}
impl ImageNames {
    pub fn stock(master: u8) -> io::Result<Self> {
        if !(4..=35).contains(&master) {
            return Err(invalid("dedicated image master must be 4..35"));
        }
        Ok(Self {
            memory: format!("/psm_AntImgM_{master}"),
            semaphore: format!("ANTELOPE_IMAGE_SEMAPHORE{master}"),
        })
    }
}

fn name(value: &str, memory: bool) -> io::Result<CString> {
    let body = value.strip_prefix('/').unwrap_or(value);
    if value.len() > 30
        || body.is_empty()
        || (memory && !value.starts_with('/'))
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(invalid("invalid bounded POSIX image object name"));
    }
    CString::new(value).map_err(|_| invalid("invalid POSIX name"))
}

struct Memory {
    name: CString,
    file: File,
    mapping: Option<NonNull<libc::c_void>>,
    identity: Option<(libc::dev_t, libc::ino_t)>,
}

fn stat(file: &File) -> io::Result<libc::stat> {
    let mut result = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(file.as_raw_fd(), result.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { result.assume_init() })
}

impl Memory {
    fn create(name: CString) -> io::Result<Self> {
        let fd = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut memory = Self {
            name,
            file: unsafe { File::from_raw_fd(fd) },
            mapping: None,
            identity: None,
        };
        let before = stat(&memory.file)?;
        // Darwin reports (0,0) for distinct POSIX memory objects. Those values
        // cannot establish identity; this case uses the exclusive-creator
        // lifecycle contract, as the named semaphore necessarily does too.
        if before.st_dev != 0 || before.st_ino != 0 {
            memory.identity = Some((before.st_dev, before.st_ino));
        }
        if before.st_uid != unsafe { libc::geteuid() } || before.st_mode & 0o777 != 0o600 {
            return Err(invalid("image memory owner or permissions are invalid"));
        }
        memory.file.set_len(IMAGE_MEMORY_BYTES as u64)?;
        let pointer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                IMAGE_MEMORY_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                memory.file.as_raw_fd(),
                0,
            )
        };
        if pointer == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(pointer) = NonNull::new(pointer) else {
            unsafe {
                libc::munmap(pointer, IMAGE_MEMORY_BYTES);
            }
            return Err(invalid("null image mapping"));
        };
        memory.mapping = Some(pointer);
        Ok(memory)
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        if let Some(mapping) = self.mapping.take() {
            unsafe {
                libc::munmap(mapping.as_ptr(), IMAGE_MEMORY_BYTES);
            }
        }
        if self.identity.is_none() {
            // The name was created with O_EXCL by this owner. Callers must not
            // unlink/recreate either name while the publisher is alive.
            unsafe {
                libc::shm_unlink(self.name.as_ptr());
            }
            return;
        }
        // On systems exposing an identity, retain observed replacements.
        let fd = unsafe { libc::shm_open(self.name.as_ptr(), libc::O_RDONLY, 0) };
        if fd >= 0 {
            let file = unsafe { File::from_raw_fd(fd) };
            if let Ok(current) = stat(&file) {
                if self.identity == Some((current.st_dev, current.st_ino))
                    && current.st_uid == unsafe { libc::geteuid() }
                {
                    unsafe {
                        libc::shm_unlink(self.name.as_ptr());
                    }
                }
            }
        }
    }
}

struct Signal {
    name: CString,
    handle: NonNull<libc::sem_t>,
}
impl Signal {
    fn create(name: CString) -> io::Result<Self> {
        let pointer =
            unsafe { libc::sem_open(name.as_ptr(), libc::O_CREAT | libc::O_EXCL, 0o600u32, 0u32) };
        if pointer == libc::SEM_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            name,
            handle: NonNull::new(pointer).ok_or_else(|| invalid("null image semaphore"))?,
        })
    }
    fn notify(&mut self) -> io::Result<()> {
        // Stock's Darwin max-count-one path consumes a pending notification
        // before posting the newest frame. It does not accumulate a frame queue.
        loop {
            if unsafe { libc::sem_trywait(self.handle.as_ptr()) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == io::ErrorKind::WouldBlock {
                break;
            }
            return Err(error);
        }
        if unsafe { libc::sem_post(self.handle.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
impl Drop for Signal {
    fn drop(&mut self) {
        unsafe {
            libc::sem_close(self.handle.as_ptr());
            libc::sem_unlink(self.name.as_ptr());
        }
    }
}

/// An exclusive creator, with clients opening and closing existing objects.
/// It refuses preexisting memory/semaphore names, rather than replacing them.
/// Callers must keep exclusive lifecycle ownership: peers may not unlink or
/// recreate either name until this publisher has been dropped. Darwin's shm
/// stat data and POSIX semaphore handles cannot authenticate a replacement.
/// Image publication follows stock's write-then-notify contract, not an atomic
/// double-buffer protocol. The renderer must supply complete premultiplied data.
pub struct ImagePublisher {
    memory: Memory,
    signal: Signal,
    quarantined: bool,
}
impl ImagePublisher {
    pub fn create(names: &ImageNames) -> io::Result<Self> {
        // Validate both names before creating anything.
        let memory_name = name(&names.memory, true)?;
        let semaphore_name = name(&names.semaphore, false)?;
        let memory = Memory::create(memory_name)?;
        let signal = Signal::create(semaphore_name)?;
        Ok(Self {
            memory,
            signal,
            quarantined: false,
        })
    }
    pub fn publish(&mut self, encoded: &[u8]) -> io::Result<()> {
        if self.quarantined {
            return Err(io::Error::other("image publisher is quarantined"));
        }
        let frame = decode_image(encoded)?;
        if encoded.len() != IMAGE_HEADER_BYTES + frame.pixels.len() {
            return Err(invalid("publisher needs exactly one image, without a tail"));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                encoded.as_ptr(),
                self.memory
                    .mapping
                    .expect("created mapping")
                    .as_ptr()
                    .cast::<u8>(),
                encoded.len(),
            );
        }
        let result = self.signal.notify();
        if result.is_err() {
            self.quarantined = true;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fn names() -> ImageNames {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        ImageNames {
            memory: format!("/acafi_{}_{id}", std::process::id()),
            semaphore: format!("/acafs_{}_{id}", std::process::id()),
        }
    }

    fn mapped_read(file: &File, len: usize) -> Vec<u8> {
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                IMAGE_MEMORY_BYTES,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED);
        let mut bytes = vec![0; len];
        // These tests publish synchronously before the read, with no concurrent
        // writer. Darwin's POSIX shm descriptors cannot be read with pread.
        unsafe {
            std::ptr::copy_nonoverlapping(mapping.cast::<u8>(), bytes.as_mut_ptr(), len);
            libc::munmap(mapping, IMAGE_MEMORY_BYTES);
        }
        bytes
    }

    #[test]
    fn width_height_pixel_bytes_and_opaque_tail_match_stock_envelope() {
        let pixels = [1, 2, 3, 255, 4, 5, 6, 255];
        let mut bytes = encode_image(2, 1, &pixels).unwrap();
        assert_eq!(&bytes[..8], &[2, 0, 0, 0, 1, 0, 0, 0]);
        bytes.extend_from_slice(&[99; 20]);
        let frame = decode_image(&bytes).unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.pixels, pixels);
    }

    #[test]
    fn all_lengths_zero_dimensions_overflow_and_fixed_mapping_bounds_are_checked() {
        for bytes in [
            vec![],
            vec![0; 7],
            vec![0; 8],
            vec![0xff; 8],
            vec![0; IMAGE_MEMORY_BYTES + 1],
        ] {
            assert!(decode_image(&bytes).is_err());
        }
        for (width, height) in [
            (0, 1),
            (1, 0),
            (u32::MAX, 1),
            (u32::MAX, u32::MAX),
            (1024, 1024),
        ] {
            assert!(encode_image(width, height, &[]).is_err());
        }
        assert!(encode_image(1, 1, &[0; 3]).is_err());
        let good = encode_image(1, 1, &[0; 4]).unwrap();
        assert!(decode_image(&good[..11]).is_err());
        let pixels = vec![0; (IMAGE_MEMORY_BYTES - 8) / 4 * 4];
        assert!(encode_image(((IMAGE_MEMORY_BYTES - 8) / 4) as u32, 1, &pixels).is_ok());
    }

    #[test]
    fn stock_names_and_private_names_are_bounded_before_creation() {
        let names = ImageNames::stock(4).unwrap();
        assert_eq!(names.memory, "/psm_AntImgM_4");
        assert_eq!(names.semaphore, "ANTELOPE_IMAGE_SEMAPHORE4");
        for master in [0, 3, 36, 255] {
            assert!(ImageNames::stock(master).is_err());
        }
        for invalid_name in [
            "",
            "/",
            "/one/two",
            "/with space",
            "/a\0b",
            "abcdefghijklmnopqrstuvwxyzabcde",
        ] {
            assert!(name(invalid_name, true).is_err());
        }
    }

    #[test]
    fn real_mapping_and_notifications_coalesce_and_cleanup() {
        let names = names();
        let memory_name = name(&names.memory, true).unwrap();
        let semaphore_name = name(&names.semaphore, false).unwrap();
        let mut publisher = ImagePublisher::create(&names).unwrap();
        let fd = unsafe { libc::shm_open(memory_name.as_ptr(), libc::O_RDONLY, 0) };
        assert!(fd >= 0);
        let file = unsafe { File::from_raw_fd(fd) };
        assert_eq!(file.metadata().unwrap().len(), IMAGE_MEMORY_BYTES as u64);
        let handle = unsafe { libc::sem_open(semaphore_name.as_ptr(), 0) };
        assert_ne!(handle, libc::SEM_FAILED);
        assert_ne!(unsafe { libc::sem_trywait(handle) }, 0);
        let frame = encode_image(2, 1, &[0, 0, 0, 255, 1, 2, 3, 255]).unwrap();
        for _ in 0..3 {
            publisher.publish(&frame).unwrap();
        }
        assert_eq!(unsafe { libc::sem_trywait(handle) }, 0);
        assert_ne!(unsafe { libc::sem_trywait(handle) }, 0);
        let bytes = mapped_read(&file, frame.len());
        assert_eq!(bytes, frame);
        drop(publisher);
        assert_eq!(
            unsafe { libc::shm_open(memory_name.as_ptr(), libc::O_RDONLY, 0) },
            -1
        );
        assert_eq!(
            unsafe { libc::sem_open(semaphore_name.as_ptr(), 0) },
            libc::SEM_FAILED
        );
        // The client's already-open handles survive the owner's unlink.
        assert_eq!(mapped_read(&file, frame.len()), frame);
        unsafe {
            libc::sem_close(handle);
        }
    }

    #[test]
    fn existing_memory_is_not_truncated_and_second_owner_is_refused() {
        let names = names();
        let mut first = ImagePublisher::create(&names).unwrap();
        let frame = encode_image(1, 1, &[1, 2, 3, 255]).unwrap();
        first.publish(&frame).unwrap();
        assert!(ImagePublisher::create(&names).is_err());
        let memory_name = name(&names.memory, true).unwrap();
        let fd = unsafe { libc::shm_open(memory_name.as_ptr(), libc::O_RDONLY, 0) };
        assert!(fd >= 0);
        let file = unsafe { File::from_raw_fd(fd) };
        let bytes = mapped_read(&file, frame.len());
        assert_eq!(bytes, frame);
    }

    #[test]
    fn existing_semaphore_is_preserved_and_new_memory_rolls_back() {
        let names = names();
        let semaphore_name = name(&names.semaphore, false).unwrap();
        let memory_name = name(&names.memory, true).unwrap();
        let owner = Signal::create(semaphore_name.clone()).unwrap();
        drop(Memory::create(memory_name.clone()).unwrap());
        assert_eq!(
            ImagePublisher::create(&names).err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            unsafe { libc::shm_open(memory_name.as_ptr(), libc::O_RDONLY, 0) },
            -1
        );
        assert_eq!(unsafe { libc::sem_post(owner.handle.as_ptr()) }, 0);
        assert_eq!(unsafe { libc::sem_trywait(owner.handle.as_ptr()) }, 0);
        drop(owner);
    }

    #[test]
    fn invalid_frame_does_not_modify_memory_or_consume_pending_notification() {
        let names = names();
        let mut publisher = ImagePublisher::create(&names).unwrap();
        let frame = encode_image(1, 1, &[1, 2, 3, 255]).unwrap();
        publisher.publish(&frame).unwrap();
        assert!(publisher.publish(&[0; 8]).is_err());
        assert_eq!(mapped_read(&publisher.memory.file, frame.len()), frame);
        let sem = name(&names.semaphore, false).unwrap();
        let handle = unsafe { libc::sem_open(sem.as_ptr(), 0) };
        assert_ne!(handle, libc::SEM_FAILED);
        assert_eq!(unsafe { libc::sem_trywait(handle) }, 0);
        unsafe {
            libc::sem_close(handle);
        }
    }

    #[test]
    fn kernel_object_metadata_is_observed_for_lifecycle_design() {
        let first = names();
        let second = names();
        let a = Memory::create(name(&first.memory, true).unwrap()).unwrap();
        let b = Memory::create(name(&second.memory, true).unwrap()).unwrap();
        let x = stat(&a.file).unwrap();
        let y = stat(&b.file).unwrap();
        println!(
            "POSIX_IMAGE_OBJECT_IDENTITIES {:?} {:?}",
            (x.st_dev, x.st_ino, x.st_uid, x.st_mode),
            (y.st_dev, y.st_ino, y.st_uid, y.st_mode)
        );
        assert_eq!(x.st_uid, unsafe { libc::geteuid() });
        assert_eq!(y.st_uid, unsafe { libc::geteuid() });
    }

    #[test]
    fn private_semaphore_uses_the_stock_basename_form_without_touching_stock_names() {
        let mut names = names();
        names.semaphore = names.semaphore.trim_start_matches('/').into();
        let mut publisher = ImagePublisher::create(&names).unwrap();
        publisher
            .publish(&encode_image(1, 1, &[0, 0, 0, 0]).unwrap())
            .unwrap();
        let sem = name(&names.semaphore, false).unwrap();
        let reader = unsafe { libc::sem_open(sem.as_ptr(), 0) };
        assert_ne!(reader, libc::SEM_FAILED);
        assert_eq!(unsafe { libc::sem_trywait(reader) }, 0);
        unsafe {
            libc::sem_close(reader);
        }
    }
}

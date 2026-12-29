//! A running MCP server verifies its executable once and retains the verified
//! file handle. Windows denies writers for that handle's lifetime. Allowing
//! rename/delete lets the installer replace the binary. An old server then
//! detects the different file object and the caller must use the new process.
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::Mutex;

struct VerifiedCore {
    _file: File,
    identity: FileId,
    digest: String,
}

static VERIFIED: Mutex<Option<VerifiedCore>> = Mutex::new(None);

// The short file index used for incremental index watermarks is not a
// unique identifier on all Windows filesystems. Use FILE_ID_INFO for this
// integrity decision. Without an identity, hash again on the next call.
#[repr(C)]
#[derive(Default, PartialEq, Eq)]
struct FileId {
    volume: u64,
    id: [u8; 16],
}

fn file_id(file: &File) -> Option<FileId> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    #[allow(clashing_extern_declarations)]
    extern "system" {
        fn GetFileInformationByHandleEx(
            handle: *mut c_void,
            class: i32,
            buffer: *mut c_void,
            size: u32,
        ) -> i32;
    }
    let mut id = FileId::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            18,
            (&mut id as *mut FileId).cast(),
            std::mem::size_of::<FileId>() as u32,
        )
    };
    (ok != 0 && id.volume != 0 && id.id != [0; 16]).then_some(id)
}

pub(crate) fn verify(path: &Path, expected: &str) -> Result<(), &'static str> {
    const SHARE_READ_DELETE: u32 = 0x1 | 0x4;
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_DELETE)
        .open(path)
        .map_err(|_| "kb_reader_hash_unavailable")?;
    let id = file_id(&file);
    let mut cache = VERIFIED.lock().map_err(|_| "kb_reader_hash_unavailable")?;
    if let Some(verified) = cache.as_ref() {
        if id.as_ref() != Some(&verified.identity) {
            return Err("kb_reader_core_replaced");
        }
        return verified
            .digest
            .eq_ignore_ascii_case(expected)
            .then_some(())
            .ok_or("kb_reader_hash_mismatch");
    }
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).map_err(|_| "kb_reader_hash_unavailable")?;
    let digest = crate::recall::hash::hex_lookup(&hasher.finalize());
    if !digest.eq_ignore_ascii_case(expected) {
        return Err("kb_reader_hash_mismatch");
    }
    if let Some(identity) = id {
        *cache = Some(VerifiedCore {
            _file: file,
            identity,
            digest,
        });
    }
    Ok(())
}

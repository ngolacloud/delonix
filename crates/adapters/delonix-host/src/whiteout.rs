//! overlayfs whiteouts: the entries that hide a file of the layers below.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Creates a char-dev `0:0` at `path` (an overlay whiteout), making its parents.
pub fn create(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `c` is a valid NUL-terminated path owned by this frame; a char
    // device with rdev 0 is overlayfs's whiteout, and `mode` 0 matches the
    // `000` the image's own marker carried.
    let r = unsafe { libc::mknod(c.as_ptr(), libc::S_IFCHR, 0) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The layer, under `wh_root`, that keeps the store's own `.extracted` file out of
/// the container.
///
/// The file says a layer was unpacked to the end and is published with it, so it
/// stays in the shared layer and is hidden here instead. `None` where the whiteout
/// cannot be made: the file is harmless and no reason to refuse a container.
pub fn hide_store_marker(wh_root: &Path) -> Option<String> {
    let top = wh_root.join("top");
    let _ = std::fs::remove_dir_all(&top);
    create(&top.join(".extracted")).ok()?;
    Some(top.to_string_lossy().into_owned())
}

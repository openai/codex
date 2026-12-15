use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::os::fd::AsRawFd;
use std::os::raw::c_char;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::bazel_bwrap;
use crate::exec_util::argv_to_cstrings;
use crate::exec_util::make_files_inheritable;
use crate::proxy_lifecycle::move_fd_above_stdio;
use codex_install_context::InstallContext;
use codex_utils_absolute_path::AbsolutePathBuf;
use rustix::fs;
use sha2::Digest as _;
use sha2::Sha256;

const SHA256_HEX_LEN: usize = 64;
const NULL_SHA256_DIGEST: [u8; 32] = [0; 32];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BundledBwrapLauncher {
    program: AbsolutePathBuf,
}

/// Keep the installed bwrap open across an upgrade. On the first enabled launch,
/// the initializer copies the retained file, seals the copy, and verifies its digest.
pub fn prepare_bundled_bwrap(
    exe: &Path,
) -> impl FnMut() -> io::Result<Option<File>> + Send + use<> {
    let source = running_installation_bwrap(exe)
        .map(|program| -> io::Result<_> {
            let file = File::options()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(program.as_path())?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("invalid bundled bubblewrap file"));
            }
            Ok((program, File::from(move_fd_above_stdio(file.into())?)))
        })
        .transpose();
    move || {
        let source = match &source {
            Ok(Some(source)) => source,
            Ok(None) => return Ok(None),
            Err(err) => return Err(io::Error::new(err.kind(), err.to_string())),
        };
        let (program, file) = source;
        seal_bundled_bwrap(file, program.as_path()).map(Some)
    }
}

fn seal_bundled_bwrap(source: &File, path: &Path) -> io::Result<File> {
    use rustix::fs::MemfdFlags;
    use rustix::fs::SealFlags;
    use rustix::fs::fcntl_add_seals;
    use rustix::fs::memfd_create;

    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let expected = expected_sha256().ok_or(io::ErrorKind::Unsupported)?;
    let size = source.metadata()?.len();
    if size > MAX_BYTES {
        return Err(io::Error::other("bundled bwrap exceeds 8 MiB"));
    }
    // Check execution permission on the same inode whose bytes we are about to copy.
    fs::accessat(
        fs::CWD,
        format!("/proc/self/fd/{}", source.as_raw_fd()),
        fs::Access::EXEC_OK,
        fs::AtFlags::EACCESS,
    )?;
    // The source may grow after the size check. Bound both reads to the inspected size.
    let mut source = File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?.take(size);
    let mut limit = libc::rlimit64 {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit64 writes the process limits to a valid output pointer.
    let status = unsafe { libc::getrlimit64(libc::RLIMIT_FSIZE, &raw mut limit) };
    if status == -1 || size > limit.rlim_cur {
        // Treat the size limit as unsupported only after authenticating the bundle.
        verify_digest(&mut source, Some(expected), path)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if source.limit() != 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        return Err(io::ErrorKind::Unsupported.into());
    }
    let memfd_error = |err| match err {
        rustix::io::Errno::NOSYS | rustix::io::Errno::ACCESS | rustix::io::Errno::PERM => {
            io::Error::new(io::ErrorKind::Unsupported, err)
        }
        err => io::Error::from(err),
    };
    let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
    let fd = match memfd_create("codex-bwrap", flags | MemfdFlags::EXEC) {
        Err(rustix::io::Errno::INVAL) => memfd_create("codex-bwrap", flags),
        result => result,
    }
    .map_err(memfd_error)?;
    let mut image = File::from(fd);
    io::copy(&mut source, &mut image)?;
    let seals = SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL;
    fcntl_add_seals(&image, seals).map_err(memfd_error)?;
    image.rewind()?;
    verify_digest(&image, Some(expected), path)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    // Reopen read-only with an independent offset and release the writable handle.
    let file = File::open(format!("/proc/self/fd/{}", image.as_raw_fd()))?;
    Ok(File::from(move_fd_above_stdio(file.into())?))
}

pub(crate) fn launcher() -> Option<BundledBwrapLauncher> {
    let program = running_installation_bwrap(&std::env::current_exe().ok()?)?;
    Some(BundledBwrapLauncher { program })
}

fn running_installation_bwrap(exe: &Path) -> Option<AbsolutePathBuf> {
    find_program(InstallContext::current(), exe, Path::new("."), |key| {
        std::env::var_os(key)
    })
}

/// Discover the bundled fallback for an explicit launcher and its environment.
pub fn find_bundled_bwrap_for_exe(
    exe: &Path,
    command_cwd: &Path,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<AbsolutePathBuf> {
    let exe = std::fs::canonicalize(exe).ok()?;
    let context = InstallContext::from_exe(
        /*is_macos*/ false,
        Some(&exe),
        /*method_override*/ None,
    );
    find_program(&context, &exe, command_cwd, env)
}

fn find_program(
    context: &InstallContext,
    exe: &Path,
    cwd: &Path,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<AbsolutePathBuf> {
    find_for_install_context(context)
        .or_else(|| find_legacy_for_exe(exe, bazel_bwrap::candidate(cwd, env)))
}

impl BundledBwrapLauncher {
    pub(crate) fn exec(&self, argv: Vec<OsString>, preserved_files: Vec<File>) -> ! {
        let bwrap_file = File::open(self.program.as_path()).unwrap_or_else(|err| {
            panic!(
                "failed to open bundled bubblewrap {}: {err}",
                self.program.as_path().display()
            )
        });
        if let Err(err) = verify_digest(&bwrap_file, expected_sha256(), self.program.as_path()) {
            eprintln!("{err}");
            std::process::exit(crate::BUNDLED_BWRAP_DIGEST_VERIFICATION_FAILURE_EXIT_CODE);
        }

        exec_file(&bwrap_file, argv, preserved_files)
    }
}

pub(crate) fn exec_file(bwrap_file: &File, argv: Vec<OsString>, preserved_files: Vec<File>) -> ! {
    make_files_inheritable(&preserved_files);
    let fd_path = format!("/proc/self/fd/{}", bwrap_file.as_raw_fd());
    let program_cstring = CString::new(fd_path.as_str())
        .unwrap_or_else(|err| panic!("invalid bundled bubblewrap fd path: {err}"));
    let cstrings = argv_to_cstrings(argv);
    let mut argv_ptrs: Vec<*const c_char> = cstrings
        .iter()
        .map(CString::as_c_str)
        .map(CStr::as_ptr)
        .collect();
    argv_ptrs.push(std::ptr::null());

    // SAFETY: `program_cstring` and every entry in `argv_ptrs` are valid C
    // strings for the duration of the call. On success `execv` does not return.
    unsafe {
        libc::execv(program_cstring.as_ptr(), argv_ptrs.as_ptr());
    }
    let err = std::io::Error::last_os_error();
    panic!("failed to exec bundled bubblewrap via {fd_path}: {err}")
}

fn find_for_install_context(context: &InstallContext) -> Option<AbsolutePathBuf> {
    context
        .bundled_resource("bwrap")
        .filter(|path| is_executable_file(path))
}

fn find_legacy_for_exe(exe: &Path, bazel_candidate: Option<PathBuf>) -> Option<AbsolutePathBuf> {
    legacy_candidates_for_exe(exe, bazel_candidate)
        .into_iter()
        .find(|candidate| is_executable_file(candidate))
        .map(|path| {
            AbsolutePathBuf::from_absolute_path(&path).unwrap_or_else(|err| {
                panic!(
                    "failed to normalize bundled bubblewrap path {}: {err}",
                    path.display()
                )
            })
        })
}

fn legacy_candidates_for_exe(exe: &Path, bazel_candidate: Option<PathBuf>) -> Vec<PathBuf> {
    let Some(exe_dir) = exe.parent() else {
        return Vec::new();
    };

    let mut candidates = Vec::new();
    candidates.push(exe_dir.join("codex-resources").join("bwrap"));
    if let Some(package_target_dir) = exe_dir.parent() {
        candidates.push(package_target_dir.join("codex-resources").join("bwrap"));
    }
    candidates.push(exe_dir.join("bwrap"));
    if let Some(path) = bazel_candidate {
        candidates.push(path);
    }
    candidates
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

fn expected_sha256() -> Option<[u8; 32]> {
    static EXPECTED: OnceLock<Option<[u8; 32]>> = OnceLock::new();
    *EXPECTED.get_or_init(|| {
        let raw_digest = option_env!("CODEX_BWRAP_SHA256")?;
        let digest = parse_sha256_hex(raw_digest)
            .unwrap_or_else(|err| panic!("invalid CODEX_BWRAP_SHA256 value: {err}"));
        (digest != NULL_SHA256_DIGEST).then_some(digest)
    })
}

fn verify_digest(
    mut file: impl Read,
    expected: Option<[u8; 32]>,
    path: &Path,
) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };

    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = file.read(&mut buffer).map_err(|err| {
            format!(
                "failed to read bundled bubblewrap {} for digest verification: {err}",
                path.display()
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    let actual: [u8; 32] = hasher.finalize().into();
    if actual == expected {
        return Ok(());
    }

    Err(format!(
        "bundled bubblewrap digest mismatch for {}: expected sha256:{}, got sha256:{}",
        path.display(),
        bytes_to_hex(&expected),
        bytes_to_hex(&actual),
    ))
}

fn parse_sha256_hex(raw: &str) -> Result<[u8; 32], String> {
    if raw.len() != SHA256_HEX_LEN {
        return Err(format!(
            "expected {SHA256_HEX_LEN} hex characters, got {}",
            raw.len()
        ));
    }

    let mut digest = [0_u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        let start = index * 2;
        *byte = u8::from_str_radix(&raw[start..start + 2], 16)
            .map_err(|err| format!("invalid hex byte at offset {start}: {err}"))?;
    }
    Ok(digest)
}

fn bytes_to_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(SHA256_HEX_LEN);
    for byte in bytes {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    hex
}

#[cfg(test)]
#[path = "bundled_bwrap_tests.rs"]
mod tests;

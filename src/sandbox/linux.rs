use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::PermissionSection;
use crate::error::{FactoryError, Result};

use super::{
    denied_read_paths, factory_config_dirs, protected_write_paths, sandbox_env_enabled,
    SandboxLaunch, SandboxPolicy,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn unavailable_message() -> String {
    "restricted execution requires OS sandbox enforcement (Bubblewrap + seccomp), but sandboxing is disabled or unavailable"
        .to_string()
}

fn sandbox_err(message: impl Into<String>) -> FactoryError {
    FactoryError::SandboxUnavailable {
        message: format!("Bubblewrap + seccomp sandbox unavailable: {}", message.into()),
    }
}

pub fn prepare(
    permissions: &PermissionSection,
    worktree: &Path,
    command: &str,
    skip_probe: bool,
) -> Result<SandboxLaunch> {
    prepare_inner(permissions, worktree, command, skip_probe, None)
}

/// Prepare a read-only Advisor launch with a writable isolated scratch
/// directory. Fails closed when Bubblewrap + seccomp enforcement is
/// unavailable.
pub fn prepare_read_only(
    permissions: &PermissionSection,
    worktree: &Path,
    scratch: &Path,
    command: &str,
    skip_probe: bool,
) -> Result<SandboxLaunch> {
    std::fs::create_dir_all(scratch).map_err(|e| {
        sandbox_err(format!(
            "cannot create isolated advisor scratch directory {}: {e}",
            scratch.display()
        ))
    })?;
    prepare_inner(permissions, worktree, command, skip_probe, Some(scratch))
}

fn prepare_inner(
    permissions: &PermissionSection,
    worktree: &Path,
    command: &str,
    skip_probe: bool,
    read_only_scratch: Option<&Path>,
) -> Result<SandboxLaunch> {
    if !sandbox_env_enabled() {
        return Err(sandbox_err(
            "FACTORY_SANDBOX=0 disables the mandatory Bubblewrap + seccomp sandbox; unset FACTORY_SANDBOX or set it to 1 to execute tasks",
        ));
    }
    let bwrap = find_bwrap()?;
    let mut policy = SandboxPolicy::from_permissions(permissions);
    if read_only_scratch.is_some() {
        policy.file_write = false;
    }
    if !skip_probe {
        verify_bwrap(&bwrap, &policy)?;
    }

    let mut launch = SandboxLaunch::new(bwrap, Vec::new());
    if policy.file_write {
        // Linux matches macOS allow-by-default writes: ordinary files inside
        // and outside the worktree are writable, subject to OS permissions and
        // the read-only protected binds below.
        launch.push_arg("--bind");
        launch.push_arg("/");
        launch.push_arg("/");
    } else {
        launch.push_arg("--ro-bind");
        launch.push_arg("/");
        launch.push_arg("/");
    }
    if let Some(scratch) = read_only_scratch {
        // Overlay the isolated Factory-owned scratch directory on the
        // read-only root so only this location is writable.
        launch.push_arg("--bind");
        launch.push_arg(scratch.as_os_str().to_os_string());
        launch.push_arg(scratch.as_os_str().to_os_string());
    }
    // Provide standard device nodes inside the sandbox regardless of the
    // bind flags applied to the root filesystem.
    launch.push_arg("--dev");
    launch.push_arg("/dev");
    if !policy.network {
        launch.push_arg("--unshare-net");
    }

    // When the filesystem is read-only root binding already blocks every
    // write; only read-write sandboxes need protected mount targets.
    if policy.file_write {
        // Worktree `.factory` is usually absent (it is untracked in the
        // primary repository). Create an empty mount target so a read-only
        // bind denies writes even when the protected path is absent at
        // startup; an empty directory is invisible to Git status/diff.
        for dir in factory_config_dirs(worktree) {
            if !dir.exists() {
                std::fs::create_dir_all(&dir).map_err(|e| {
                    sandbox_err(format!(
                        "cannot prepare protected configuration path {}: {e}",
                        dir.display()
                    ))
                })?;
            }
        }
        for path in protected_write_paths(worktree) {
            // Bind the canonical target for symlinks; raw symlink paths are
            // not valid mount destinations.
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => continue,
                Ok(_) => {}
                Err(_) => continue,
            }
            launch.push_arg("--ro-bind");
            launch.push_arg(path.as_os_str().to_os_string());
            launch.push_arg(path.as_os_str().to_os_string());
        }
    }

    // Deny reads of credential paths by shadowing existing entries with an
    // empty read-only directory (or /dev/null for regular files).
    let mut empty_dir: Option<PathBuf> = None;
    for path in denied_read_paths() {
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            // Canonical target is included by denied_read_paths().
            continue;
        }
        if meta.is_dir() {
            let placeholder = match &empty_dir {
                Some(existing) => existing.clone(),
                None => {
                    let dir = create_empty_dir()?;
                    launch.add_cleanup(dir.clone());
                    empty_dir = Some(dir.clone());
                    dir
                }
            };
            launch.push_arg("--ro-bind");
            launch.push_arg(placeholder);
            launch.push_arg(path);
        } else {
            launch.push_arg("--ro-bind");
            launch.push_arg("/dev/null");
            launch.push_arg(path);
        }
    }

    launch.push_arg("--die-with-parent");
    launch.push_arg("--seccomp");
    let seccomp_fd = create_seccomp_fd(!policy.subprocess)?;
    launch.set_seccomp_fd(seccomp_fd);
    launch.push_arg(seccomp_fd.to_string());
    launch.push_arg("--");
    launch.push_arg("/bin/sh");
    launch.push_arg("-c");
    let shell_command = if policy.subprocess {
        command.to_string()
    } else {
        exec_direct_command(command).unwrap_or_else(|| command.to_string())
    };
    launch.push_arg(shell_command);
    Ok(launch)
}

/// Rewrite a single simple external command to run through the shell `exec`
/// builtin so `/bin/sh -c` does not fork before starting the executor.
///
/// Ubuntu's `/bin/sh` is dash, which forks even for `sh -c '/path/to/program'`.
/// The mandatory subprocess-denying seccomp filter correctly blocks that fork.
/// `exec` replaces the shell process with the external program without creating
/// a child while preserving shell quoting, expansions, redirections and leading
/// environment assignments. Compound commands and shell builtins keep their
/// original form: builtins need no fork, and compound commands may rely on
/// shell state. Returns `None` when the command must be left unchanged.
fn exec_direct_command(command: &str) -> Option<String> {
    const NONE: u8 = 0;
    const SINGLE: u8 = 1;
    const DOUBLE: u8 = 2;

    let mut quote = NONE;
    let mut escaped = false;
    let mut token_start: Option<usize> = None;
    let mut token_decoded = String::new();
    let mut first_word: Option<(usize, String)> = None;
    let mut redir_target = false;

    let mut chars = command.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        match quote {
            SINGLE => {
                if ch == '\'' {
                    quote = NONE;
                } else {
                    token_decoded.push(ch);
                }
                continue;
            }
            DOUBLE => {
                if escaped {
                    escaped = false;
                    token_decoded.push(ch);
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quote = NONE;
                } else if ch == '`' {
                    return None;
                } else if ch == '$' {
                    if command[idx + 1..].starts_with('(') {
                        return None;
                    }
                    token_decoded.push(ch);
                } else {
                    token_decoded.push(ch);
                }
                continue;
            }
            _ => {}
        }
        if escaped {
            escaped = false;
            if ch == '\n' || ch == '\r' {
                return None;
            }
            token_decoded.push(ch);
            continue;
        }
        match ch {
            '\\' => {
                token_start.get_or_insert(idx);
                escaped = true;
            }
            '\'' => {
                token_start.get_or_insert(idx);
                quote = SINGLE;
            }
            '"' => {
                token_start.get_or_insert(idx);
                quote = DOUBLE;
            }
            '`' => return None,
            '$' => {
                if command[idx + 1..].starts_with('(') {
                    return None;
                }
                token_start.get_or_insert(idx);
                token_decoded.push(ch);
            }
            ';' | '&' | '|' | '(' | ')' | '\n' | '\r' => return None,
            '#' => {
                if token_start.is_none() {
                    // Unquoted comment: leave the shell to interpret the rest.
                    return None;
                }
                token_decoded.push(ch);
            }
            ' ' | '\t' => {
                if let Some(start) = token_start.take() {
                    finish_shell_token(
                        command,
                        start,
                        idx,
                        std::mem::take(&mut token_decoded),
                        &mut redir_target,
                        &mut first_word,
                    );
                }
            }
            '<' | '>' => {
                // Consume the ampersand only as part of the unquoted
                // <& or >& operator. Leave the actual redirection to sh.
                chars.next_if(|&(_, c)| c == '&');
                if let Some(start) = token_start.take() {
                    if !redir_target && command[start..idx].bytes().all(|b| b.is_ascii_digit()) {
                        token_decoded.clear();
                        redir_target = true;
                        continue;
                    }
                    finish_shell_token(
                        command,
                        start,
                        idx,
                        std::mem::take(&mut token_decoded),
                        &mut redir_target,
                        &mut first_word,
                    );
                }
                redir_target = true;
            }
            _ => {
                token_start.get_or_insert(idx);
                token_decoded.push(ch);
            }
        }
    }
    if quote != NONE || escaped {
        return None;
    }
    if let Some(start) = token_start.take() {
        finish_shell_token(
            command,
            start,
            command.len(),
            token_decoded,
            &mut redir_target,
            &mut first_word,
        );
    }
    let (start, word) = first_word?;
    if word.is_empty() || is_shell_builtin_or_keyword(&word) {
        return None;
    }
    let mut out = String::with_capacity(command.len() + 5);
    out.push_str(&command[..start]);
    out.push_str("exec ");
    out.push_str(&command[start..]);
    Some(out)
}

fn finish_shell_token(
    command: &str,
    start: usize,
    end: usize,
    decoded: String,
    redir_target: &mut bool,
    first_word: &mut Option<(usize, String)>,
) {
    if *redir_target {
        *redir_target = false;
        return;
    }
    if first_word.is_some() {
        return;
    }
    let raw = &command[start..end];
    if is_shell_assignment(raw) {
        return;
    }
    *first_word = Some((start, decoded));
}

fn is_shell_assignment(token: &str) -> bool {
    let Some(eq) = token.find('=') else {
        return false;
    };
    if eq == 0 {
        return false;
    }
    let name = &token[..eq];
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_shell_builtin_or_keyword(word: &str) -> bool {
    matches!(
        word,
        ":" | "."
            | "["
            | "[["
            | "alias"
            | "bg"
            | "bind"
            | "break"
            | "builtin"
            | "caller"
            | "case"
            | "cd"
            | "command"
            | "compgen"
            | "complete"
            | "continue"
            | "declare"
            | "dirs"
            | "disown"
            | "do"
            | "done"
            | "echo"
            | "elif"
            | "else"
            | "enable"
            | "esac"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "false"
            | "fc"
            | "fg"
            | "fi"
            | "for"
            | "function"
            | "getopts"
            | "hash"
            | "help"
            | "history"
            | "if"
            | "in"
            | "jobs"
            | "kill"
            | "let"
            | "local"
            | "logout"
            | "popd"
            | "printf"
            | "pushd"
            | "pwd"
            | "read"
            | "readonly"
            | "return"
            | "select"
            | "set"
            | "shift"
            | "source"
            | "suspend"
            | "test"
            | "then"
            | "time"
            | "times"
            | "trap"
            | "true"
            | "type"
            | "typeset"
            | "ulimit"
            | "umask"
            | "unalias"
            | "unset"
            | "until"
            | "wait"
            | "while"
            | "{"
            | "}"
            | "!"
    )
}

fn find_bwrap() -> Result<PathBuf> {
    let path = std::env::var_os("PATH");
    find_in_path_value(path.as_ref().map(|p| p.as_os_str()), "bwrap").ok_or_else(|| {
        sandbox_err(
            "Bubblewrap (`bwrap`) was not found on PATH; install bubblewrap (Ubuntu/Debian: `sudo apt install bubblewrap`; Fedora: `sudo dnf install bubblewrap`) and retry",
        )
    })
}

fn find_in_path_value(path: Option<&std::ffi::OsStr>, name: &str) -> Option<PathBuf> {
    let path = path?;
    for dir in std::env::split_paths(path) {
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let candidate = dir.join(name);
        let meta = match std::fs::metadata(&candidate) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            continue;
        }
        let absolute = if candidate.is_absolute() {
            candidate.clone()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&candidate))
                .unwrap_or_else(|_| candidate.clone())
        };
        return Some(std::fs::canonicalize(&absolute).unwrap_or(absolute));
    }
    None
}

/// Classic BPF instruction in the kernel's `struct sock_filter` layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BpfInsn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_ALU_AND_K: u16 = 0x54;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_RET_K: u16 = 0x06;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const RET_EPERM: u32 = SECCOMP_RET_ERRNO | 1;
const RET_ENOSYS: u32 = SECCOMP_RET_ERRNO | 38;
const CLONE_THREAD: u32 = 0x0001_0000;
const SYS_CLONE3: u32 = 435;

#[cfg(target_endian = "little")]
const SECCOMP_ARGS0_LOW: u32 = 16;
#[cfg(target_endian = "big")]
const SECCOMP_ARGS0_LOW: u32 = 20;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_NATIVE: Option<u32> = Some(0xC000_003E);
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_NATIVE: Option<u32> = Some(0xC000_00B7);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const AUDIT_ARCH_NATIVE: Option<u32> = None;

#[cfg(target_arch = "x86_64")]
const SYS_FORK: Option<u32> = Some(libc::SYS_fork as u32);
#[cfg(target_arch = "x86_64")]
const SYS_VFORK: Option<u32> = Some(libc::SYS_vfork as u32);
#[cfg(not(target_arch = "x86_64"))]
const SYS_FORK: Option<u32> = None;
#[cfg(not(target_arch = "x86_64"))]
const SYS_VFORK: Option<u32> = None;

fn stmt(code: u16, k: u32) -> BpfInsn {
    BpfInsn {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jeq(k: u32, jt: u8, jf: u8) -> BpfInsn {
    BpfInsn {
        code: BPF_JMP_JEQ_K,
        jt,
        jf,
        k,
    }
}

fn ret(k: u32) -> BpfInsn {
    BpfInsn {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k,
    }
}

/// Build the mandatory seccomp program.
///
/// Seccomp is always installed. When `subprocess` is allowed the program is
/// an explicit allow-all filter so kernel/bubblewrap seccomp support is still
/// exercised. When subprocess creation is denied, process-creating clone
/// calls, fork/vfork and clone3 are denied while clone with `CLONE_THREAD`
/// remains allowed so executors can start and use threads.
pub fn bpf_instructions(deny_subprocess: bool) -> Vec<BpfInsn> {
    if !deny_subprocess {
        return vec![ret(SECCOMP_RET_ALLOW)];
    }
    let mut program = Vec::new();
    if let Some(arch) = AUDIT_ARCH_NATIVE {
        // Reject foreign ABIs (for example x32 syscalls) so the syscall
        // number table below cannot be bypassed.
        program.push(stmt(BPF_LD_W_ABS, 4));
        program.push(jeq(arch, 1, 0));
        program.push(ret(RET_EPERM));
    }
    program.push(stmt(BPF_LD_W_ABS, 0));
    // clone3 carries flags behind a pointer, so request the glibc fallback
    // to clone (where flags are in args[0]).
    program.push(jeq(SYS_CLONE3, 0, 1));
    program.push(ret(RET_ENOSYS));
    if let Some(fork) = SYS_FORK {
        program.push(jeq(fork, 0, 1));
        program.push(ret(RET_EPERM));
    }
    if let Some(vfork) = SYS_VFORK {
        program.push(jeq(vfork, 0, 1));
        program.push(ret(RET_EPERM));
    }
    // clone: allow only thread creation (CLONE_THREAD); deny new processes.
    // On false, jump over the five-instruction clone block to final allow.
    program.push(jeq(libc::SYS_clone as u32, 0, 5));
    program.push(stmt(BPF_LD_W_ABS, SECCOMP_ARGS0_LOW));
    program.push(stmt(BPF_ALU_AND_K, CLONE_THREAD));
    program.push(jeq(0, 1, 0));
    program.push(ret(SECCOMP_RET_ALLOW));
    program.push(ret(RET_EPERM));
    program.push(ret(SECCOMP_RET_ALLOW));
    program
}

fn encode_bpf(insns: &[BpfInsn]) -> Vec<u8> {
    let mut out = Vec::with_capacity(insns.len() * 8);
    for insn in insns {
        out.extend_from_slice(&insn.code.to_ne_bytes());
        out.push(insn.jt);
        out.push(insn.jf);
        out.extend_from_slice(&insn.k.to_ne_bytes());
    }
    out
}

fn unique_suffix() -> String {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

fn create_seccomp_fd(deny_subprocess: bool) -> Result<i32> {
    let bytes = encode_bpf(&bpf_instructions(deny_subprocess));
    let dir = std::env::temp_dir();
    for _ in 0..32 {
        let path = dir.join(format!("factory-seccomp-{}.bpf", unique_suffix()));
        let cpath = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| sandbox_err("seccomp filter path contains NUL"))?;
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(sandbox_err(format!(
                "cannot create seccomp filter file in {}: {err}",
                dir.display()
            )));
        }
        let mut written = 0usize;
        while written < bytes.len() {
            let n = unsafe {
                libc::write(
                    fd,
                    bytes[written..].as_ptr() as *const libc::c_void,
                    bytes.len() - written,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                unsafe { libc::close(fd) };
                let _ = std::fs::remove_file(&path);
                return Err(sandbox_err(format!("cannot write seccomp filter: {err}")));
            }
            written += n as usize;
        }
        if unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } < 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            let _ = std::fs::remove_file(&path);
            return Err(sandbox_err(format!("cannot seek seccomp filter: {err}")));
        }
        // The open descriptor (inherited by bubblewrap) keeps the filter
        // content alive; no path is left on disk.
        let _ = std::fs::remove_file(&path);
        return Ok(fd);
    }
    Err(sandbox_err(
        "cannot allocate a unique temporary seccomp filter file",
    ))
}

fn create_empty_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir();
    for _ in 0..32 {
        let path = dir.join(format!("factory-sandbox-empty-{}", unique_suffix()));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(sandbox_err(format!(
                    "cannot create empty sandbox directory in {}: {e}",
                    dir.display()
                )))
            }
        }
    }
    Err(sandbox_err(
        "cannot allocate a unique empty sandbox directory",
    ))
}

fn verify_bwrap(bwrap: &Path, policy: &SandboxPolicy) -> Result<()> {
    let fd = create_seccomp_fd(!policy.subprocess)?;
    let mut args: Vec<OsString> = vec![
        OsString::from("--bind"),
        OsString::from("/"),
        OsString::from("/"),
        OsString::from("--dev"),
        OsString::from("/dev"),
    ];
    if !policy.network {
        args.push(OsString::from("--unshare-net"));
    }
    args.push(OsString::from("--seccomp"));
    args.push(OsString::from(fd.to_string()));
    args.push(OsString::from("--die-with-parent"));
    args.push(OsString::from("--"));
    args.push(OsString::from("/bin/true"));
    let result = StdCommand::new(bwrap)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    unsafe { libc::close(fd) };
    match result {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(describe_probe_failure(&stderr))
        }
        Err(e) => Err(sandbox_err(format!(
            "cannot execute Bubblewrap at {}: {e}; install Bubblewrap or add it to PATH",
            bwrap.display()
        ))),
    }
}

fn describe_probe_failure(stderr: &str) -> FactoryError {
    let detail = if stderr.is_empty() {
        "bubblewrap exited with a nonzero status and no diagnostic".to_string()
    } else {
        stderr.to_string()
    };
    let lower = detail.to_ascii_lowercase();
    if lower.contains("seccomp") {
        sandbox_err(format!(
            "seccomp filter installation failed: {detail}; ensure the kernel supports seccomp filters (CONFIG_SECCOMP_FILTER) and Bubblewrap supports --seccomp"
        ))
    } else if lower.contains("namespace")
        || lower.contains("unshare")
        || lower.contains("user namespace")
        || lower.contains("operation not permitted")
        || lower.contains("permission denied")
        || lower.contains("uid map")
        || lower.contains("gid map")
    {
        sandbox_err(format!(
            "required namespace creation failed: {detail}; unprivileged user namespaces may be restricted (on Ubuntu 24.04 check `sysctl kernel.apparmor_restrict_unprivileged_userns`; on Fedora check `sysctl user.max_user_namespaces`); enable unprivileged user namespaces or install Bubblewrap's system profile"
        ))
    } else {
        sandbox_err(format!(
            "Bubblewrap initialization failed: {detail}; verify that Bubblewrap can create unprivileged namespaces on this host (try `bwrap --ro-bind / / --dev /dev --unshare-net /bin/true`)"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_filter_permits_everything() {
        let program = bpf_instructions(false);
        assert_eq!(program, vec![ret(SECCOMP_RET_ALLOW)]);
    }

    #[test]
    fn subprocess_filter_blocks_new_processes_not_threads() {
        let program = bpf_instructions(true);
        assert!(program.iter().any(|i| *i == jeq(SYS_CLONE3, 0, 1)));
        assert!(program.iter().any(|i| *i == ret(RET_ENOSYS)));
        assert!(program.iter().any(|i| *i == stmt(BPF_ALU_AND_K, CLONE_THREAD)));
        assert!(program.iter().any(|i| *i == ret(RET_EPERM)));
        assert!(program.iter().any(|i| *i == ret(SECCOMP_RET_ALLOW)));
        let clone_check = program
            .iter()
            .position(|i| *i == jeq(libc::SYS_clone as u32, 0, 5));
        assert!(clone_check.is_some(), "clone check missing: {program:?}");
        let encoded = encode_bpf(&program);
        assert_eq!(encoded.len(), program.len() * 8);
    }

    #[test]
    fn filter_denies_foreign_abi_and_checks_arch() {
        let program = bpf_instructions(true);
        if let Some(arch) = AUDIT_ARCH_NATIVE {
            assert_eq!(program[0], stmt(BPF_LD_W_ABS, 4));
            assert_eq!(program[1], jeq(arch, 1, 0));
            assert_eq!(program[2], ret(RET_EPERM));
        }
    }

    #[test]
    fn find_in_path_requires_executable_file() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("bwrap");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        let mut perms = std::fs::metadata(&tool).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&tool, perms).unwrap();
        assert!(find_in_path_value(Some(bin.as_os_str()), "bwrap").is_none());
        let mut perms = std::fs::metadata(&tool).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&tool, perms).unwrap();
        let found = find_in_path_value(Some(bin.as_os_str()), "bwrap").unwrap();
        assert_eq!(found, tool.canonicalize().unwrap());
    }

    #[test]
    fn exec_wrapper_runs_single_external_commands_in_place() {
        assert_eq!(
            exec_direct_command("/bin/true"),
            Some("exec /bin/true".to_string())
        );
        assert_eq!(
            exec_direct_command("omp --print --append-system-prompt='a b; c' \"$HOME/x\""),
            Some(
                "exec omp --print --append-system-prompt='a b; c' \"$HOME/x\"".to_string()
            )
        );
        assert_eq!(
            exec_direct_command("FOO=\"a b\" /bin/echo 'x y' > out.txt"),
            Some("FOO=\"a b\" exec /bin/echo 'x y' > out.txt".to_string())
        );
        assert_eq!(
            exec_direct_command("/bin/sh -c 'exit 0' 2>/dev/null"),
            Some("exec /bin/sh -c 'exit 0' 2>/dev/null".to_string())
        );
        assert_eq!(
            exec_direct_command("/bin/true 2>&1"),
            Some("exec /bin/true 2>&1".to_string())
        );
        assert_eq!(
            exec_direct_command("2>&1 FOO='a b' '/some path' 0<&3"),
            Some("2>&1 FOO='a b' exec '/some path' 0<&3".to_string())
        );
    }

    #[test]
    fn exec_wrapper_leaves_compound_and_builtin_commands_unchanged() {
        for command in [
            "printf ok",
            "printf 'partial-fail'; exit 7",
            "/bin/true && /bin/true",
            "/bin/true 2>&1 &",
            "/bin/true 2>&1 && /bin/true",
            "/bin/true \\>&1",
            "/bin/true | /bin/cat",
            "printf '%s' \"$(/bin/true)\"",
            "echo `date`",
            "FOO=bar",
            "printf '# not a comment'",
        ] {
            assert_eq!(exec_direct_command(command), None, "{command}");
        }
    }
}

use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use kaijutsu_client::{HostKeyPolicy, KeySource, SshConfig, connect_ssh, normalize_sha256_fingerprint};
use kaijutsu_client::constants::{DEFAULT_SSH_PORT, PING_TIMEOUT, RPC_BIND_KERNEL_TIMEOUT, SSH_DIAL_TIMEOUT};
use kaijutsu_types::ContextId;
use kaijutsu_web::{http, preview::Preview};
use tokio::net::TcpListener;
use tokio::task::LocalSet;
use tokio::time::{sleep, timeout};

#[derive(Parser)]
#[command(about = "Read one pinned artifact revision over loopback")]
struct Cli {
    /// Kernel SSH host.
    #[arg(long)]
    host: String,
    /// Kernel SSH port.
    #[arg(long, default_value_t = DEFAULT_SSH_PORT)]
    ssh_port: u16,
    /// OpenSSH SHA256 fingerprint of the server host key.
    #[arg(long)]
    pin_host_key: String,
    /// OpenSSH SHA256 fingerprint of the client key in the SSH agent.
    #[arg(long)]
    key_fingerprint: String,
    /// Full lowercase context ID (32 hex digits).
    #[arg(long)]
    context: String,
    /// Exact artifact:<id>@<revision> reference.
    #[arg(long)]
    artifact: String,
    /// Owner-only file containing the viewer password (64 lowercase hex digits, optional final LF).
    /// The file must not be a symlink. Use a path with trusted parent directories.
    #[arg(long)]
    credential_file: PathBuf,
    /// HTTP port on 127.0.0.1 (0 picks an ephemeral port).
    #[arg(long, default_value_t = 0)]
    http_port: u16,
}

struct Target {
    ssh: SshConfig,
    preview: Preview,
    listen: SocketAddrV4,
    credential_file: PathBuf,
}

impl Cli {
    fn target(self) -> io::Result<Target> {
        if self.host.is_empty() || self.host.chars().any(|c| c.is_whitespace() || c.is_control()) || self.ssh_port == 0 {
            return Err(invalid("Supply a kernel SSH host and a nonzero SSH port."));
        }
        let context = ContextId::parse(&self.context).ok()
            .filter(|id| !id.is_nil() && id.to_hex() == self.context)
            .ok_or_else(|| invalid("Supply a full lowercase context ID."))?;
        let preview = Preview::new(context, &self.artifact)
            .ok_or_else(|| invalid("Supply an exact artifact revision."))?;
        let ssh = SshConfig {
            host: self.host,
            port: self.ssh_port,
            username: SshConfig::default().username,
            key_source: KeySource::agent_key(fingerprint(&self.key_fingerprint, "Supply a valid --key-fingerprint.")?),
            host_key_policy: HostKeyPolicy::PinnedFingerprint(fingerprint(&self.pin_host_key, "Supply a valid --pin-host-key.")?),
        };
        Ok(Target { ssh, preview, listen: SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.http_port), credential_file: self.credential_file })
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn fingerprint(value: &str, message: &'static str) -> io::Result<String> {
    // The shared parser slices the ASCII prefix by byte offset.
    if !value.is_ascii() {
        return Err(invalid(message));
    }
    normalize_sha256_fingerprint(value).map_err(|_| invalid(message))
}

#[cfg(unix)]
fn read_credential(path: &Path) -> io::Result<String> {
    use std::io::Read;
    use rustix::fs::{FileType, Mode, OFlags, fstat, open};

    let fd = open(path, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())?;
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o077 != 0 || stat.st_mode & 0o400 == 0
    {
        return Err(invalid("Credential must be an owner-only regular file owned by the effective user."));
    }
    let mut bytes = Vec::with_capacity(66);
    std::fs::File::from(fd).take(66).read_to_end(&mut bytes)?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.len() != 64 || !bytes.iter().all(|byte| matches!(*byte, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(invalid("Credential must contain 64 lowercase hex digits and at most one final LF."));
    }
    String::from_utf8(bytes).map_err(|_| invalid("Credential must be ASCII."))
}

#[cfg(not(unix))]
fn read_credential(_: &Path) -> io::Result<String> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Private credential files require Unix."))
}

async fn serve(target: Target, password: String) -> Result<(), &'static str> {
    let Target { ssh, preview, listen, .. } = target;
    let client = timeout(SSH_DIAL_TIMEOUT, connect_ssh(ssh)).await
        .map_err(|_| "Pinned SSH connection timed out.")?.map_err(|_| "Pinned SSH connection failed.")?;
    let (kernel, kernel_id) = timeout(RPC_BIND_KERNEL_TIMEOUT, client.bind_kernel()).await
        .map_err(|_| "Kernel bind timed out.")?.map_err(|_| "Kernel bind failed.")?;
    let listener = TcpListener::bind(SocketAddr::V4(listen)).await
        .map_err(|_| "Could not bind the loopback HTTP port.")?;
    let addr = listener.local_addr().map_err(|_| "Could not get the bound loopback address.")?;
    let reference = preview.artifact_ref().to_owned();
    let slug = reference.strip_prefix("artifact:").ok_or("Invalid artifact reference.")?;
    {
        let mut out = io::stdout().lock();
        writeln!(out, "http://{addr}/artifact/{slug}").and_then(|()| out.flush())
            .map_err(|_| "Could not announce the loopback URL.")?;
    }

    let reader = kernel.clone();
    let http = http::serve(listener, &reference, &password, move || {
        let (preview, reader) = (preview.clone(), reader.clone());
        async move { preview.read(&reader).await }
    });
    let watch = async {
        loop {
            sleep(Duration::from_secs(5)).await;
            if !matches!(timeout(PING_TIMEOUT, kernel.ping()).await, Ok(Ok(ping)) if ping.kernel_id == kernel_id) {
                break;
            }
        }
    };
    let result = tokio::select! {
        _ = watch => Err("SSH connection lost; loopback preview stopped."),
        _ = http => Err("Loopback HTTP listener stopped."),
    };
    client.abort();
    result
}

fn run(cli: Cli) -> Result<(), &'static str> {
    let target = cli.target().map_err(|_| "Invalid SSH or artifact configuration. See --help.")?;
    let password = read_credential(&target.credential_file)
        .map_err(|_| "Could not read a valid owner-only viewer credential. See --help.")?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()
        .map_err(|_| "Could not initialize the preview runtime.")?;
    // RPC and HTTP connection tasks still have a reactor when the LocalSet drops.
    let _entered = runtime.enter();
    LocalSet::new().block_on(&runtime, serve(target, password))
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use clap::error::ErrorKind;

    const CONTEXT: &str = "0123456789abcdef0123456789abcdef";
    const REFERENCE: &str = "artifact:fedcba9876543210fedcba9876543210@3";

    fn fingerprint(seed: u8) -> String {
        format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode([seed; 32]))
    }

    fn argv() -> Vec<String> {
        let args: [&str; 13] = ["kaijutsu-web", "--host", "build.example", "--pin-host-key", &fingerprint(1),
            "--key-fingerprint", &fingerprint(2), "--context", CONTEXT, "--artifact", REFERENCE,
            "--credential-file", "/work/preview/viewer-password"];
        args.map(String::from).to_vec()
    }

    #[test]
    fn requires_pinned_host_and_specific_agent_key_without_alternates() {
        for flag in ["--host", "--pin-host-key", "--key-fingerprint", "--context", "--artifact", "--credential-file"] {
            let mut args = argv();
            let idx = args.iter().position(|s| s == flag).unwrap();
            args.drain(idx..idx + 2);
            assert_eq!(Cli::try_parse_from(args).err().unwrap().kind(), ErrorKind::MissingRequiredArgument, "{flag}");
        }
        for flag in ["--insecure", "--known-hosts", "--key-file", "--password", "--bind"] {
            let mut args = argv();
            args.push(flag.into());
            assert_eq!(Cli::try_parse_from(args).err().unwrap().kind(), ErrorKind::UnknownArgument, "{flag}");
        }
    }

    #[test]
    fn help_describes_loopback_pinning_and_credential_file() {
        let help = Cli::try_parse_from(["kaijutsu-web", "--help"]).err().unwrap();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        let rendered = help.to_string();
        let text = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
        for fragment in ["--pin-host-key", "--key-fingerprint", "--credential-file", "trusted parent directories", "127.0.0.1"] {
            assert!(text.contains(fragment), "missing {fragment:?}: {text}");
        }
        for flag in ["--insecure", "--key-file", "--password", "--bind"] {
            assert!(!text.contains(flag), "unexpected {flag}: {text}");
        }
    }

    #[test]
    fn config_resolves_to_a_pinned_ssh_target_and_one_ipv4_loopback_port() {
        let target = Cli::try_parse_from(argv()).unwrap().target().expect("valid pinned target");
        assert_eq!(target.ssh.host, "build.example");
        assert_eq!(target.ssh.port, 2222);
        assert_eq!(target.ssh.host_key_policy, HostKeyPolicy::PinnedFingerprint(fingerprint(1)));
        assert!(matches!(target.ssh.key_source, KeySource::AgentKey { fingerprint: key } if key == fingerprint(2)));
        assert_eq!(target.preview.artifact_ref(), REFERENCE);
        assert_eq!(target.listen, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        assert_eq!(target.credential_file.as_path(), Path::new("/work/preview/viewer-password"));

        let mut args = argv();
        args.extend(["--http-port", "8042", "--ssh-port", "2200"].map(String::from));
        let target = Cli::try_parse_from(args).unwrap().target().unwrap();
        assert_eq!(target.listen, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8042));
        assert_eq!(target.ssh.port, 2200);
    }

    #[test]
    fn rejects_noncanonical_selectors_and_bad_fingerprints() {
        for (flag, bad) in [
            ("--context", "01234567"), ("--context", "0123456789ABCDEF0123456789ABCDEF"),
            ("--context", "00000000000000000000000000000000"),
            ("--artifact", "artifact:fedcba9876543210fedcba9876543210"),
            ("--pin-host-key", "SHA256:bad"), ("--pin-host-key", "aaaaaaé"),
            ("--key-fingerprint", "MD5:bad"), ("--host", "bad host"),
        ] {
            let mut args = argv();
            let idx = args.iter().position(|s| s == flag).unwrap();
            args[idx + 1] = bad.into();
            assert_eq!(Cli::try_parse_from(args).unwrap().target().err().unwrap().kind(), io::ErrorKind::InvalidInput, "{flag} {bad}");
        }
    }

    #[cfg(unix)]
    mod credential {
        use super::*;
        use std::fs::{self, Permissions};
        use std::io::Write;
        use std::os::unix::fs::{PermissionsExt, symlink};

        const PASSWORD: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        fn fixture(data: &[u8], mode: u32) -> tempfile::NamedTempFile {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(data).unwrap();
            file.as_file().set_permissions(Permissions::from_mode(mode)).unwrap();
            file
        }

        #[test]
        fn reads_plain_owner_only_and_read_only_credentials_with_optional_lf() {
            let plain = fixture(PASSWORD.as_bytes(), 0o600);
            assert!(matches!(read_credential(plain.path()), Ok(value) if value == PASSWORD));
            let line = fixture(format!("{PASSWORD}\n").as_bytes(), 0o400);
            assert!(matches!(read_credential(line.path()), Ok(value) if value == PASSWORD));
        }

        #[test]
        fn refuses_public_files_symlinks_directories_and_nonexact_passwords() {
            let dir = tempfile::tempdir().unwrap();
            let private = fixture(PASSWORD.as_bytes(), 0o600);
            let link = dir.path().join("link");
            symlink(private.path(), &link).unwrap();
            assert!(read_credential(&link).is_err());
            assert!(read_credential(dir.path()).is_err());
            assert!(read_credential(&dir.path().join("missing")).is_err());
            for mode in [0o640, 0o604] {
                assert!(read_credential(fixture(PASSWORD.as_bytes(), mode).path()).is_err());
            }
            for bad in [format!("{PASSWORD}\r\n"), format!("{PASSWORD}\n\n"), format!(" {PASSWORD}"), PASSWORD[..63].into(), PASSWORD.to_uppercase(), "a".repeat(4096)] {
                assert!(read_credential(fixture(bad.as_bytes(), 0o600).path()).is_err());
            }
            let invalid = dir.path().join("invalid-utf8");
            fs::write(&invalid, [0xff; 64]).unwrap();
            fs::set_permissions(&invalid, Permissions::from_mode(0o600)).unwrap();
            assert!(read_credential(&invalid).is_err());
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn refuses_a_fifo_without_waiting_for_a_writer() {
            use rustix::fs::{CWD, FileType, Mode, mknodat};

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fifo");
            mknodat(CWD, &path, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || send.send(read_credential(&path).is_err()).unwrap());
            assert!(receive.recv_timeout(std::time::Duration::from_secs(3)).expect("credential read blocked on a FIFO"));
            worker.join().unwrap();
        }
    }
}

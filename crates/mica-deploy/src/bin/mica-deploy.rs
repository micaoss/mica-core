//! Device entry point for signed component installation and boot confirmation.
#![forbid(unsafe_code)]
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use mica_deploy::{
    acquisition::Acquisition,
    acquisition::Imported,
    board::Storage,
    boot::BootKind,
    core_set::{self, CoreBoot},
    defaults::{Defaults, GENERAL_CHANNEL},
    deployments::{
        BootBackend, BootReceipt, DeploymentStore, KernelExtensions, SetTarget, SharedDataFailure,
        Target, read_bounded,
    },
    factory_reset,
    power::Power,
    set_state,
    ubi::SysUbi,
    update_set::SetKind,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const USAGE: &str = "\
usage: mica-deploy <command> [<argument>...] [--<option> <value>...]

Updating by hand, with or without micad:
  update [--source <url>] [--channel <channel>] [--reboot]
                  check, download and install the newest core set, else
                  the newest system
  update --archive <file> [--reboot]
                  install the system or set an offline update archive
                  carries
  update --auto   what the update timer runs: the online update when the
                  update policy is auto, else nothing; it never reboots
  rollback [--reboot]
                  return to the retained previous system
  factory-reset [--reboot]
                  return to the running system at the next boot: DATA is
                  made again, and every other system and pending set goes
  factory-reset --cancel
                  cancel a staged factory reset
  import <archive>
                  stage an offline update archive
  status          the boot, the deployments and the sets
  help            this text
  version         the version, as mica-deploy <version>

The steps, as micad runs them:
  probe | discard | gc | confirm | booted | fail-boot | reject <id>
  trial-deadline  on a trial boot, wait until confirmS seconds of uptime;
                  unless the boot was confirmed by then, fail it and reboot
  factory-reset --by <console|api|cli> --source <text> | --finish
  check [--source <url>]
  fetch [--source <url>]
  set-check --kind <kind> [--source <url>] [--channel <channel>] [--deployment <descriptor>]
  set-fetch --kind <kind> [--source <url>] [--channel <channel>] [--deployment <descriptor>]
  install <descriptor> --objects <dir> [--core-set <set>]
          [--extension <descriptor>]... [--drop-extension <name>]...
  set-install <set> --objects <dir>
  firmware-readback [<manifest>] [--record]

Driver extensions:
  extension-install <descriptor> --objects <dir>
                  install a driver extension for the running kernel, or the
                  kernel of the system on trial, from ext.img and
                  ext.roothash.p7s in <dir>; the next boots try it, and a
                  healthy one keeps it
  extension-remove <name> [--kernel <id>]
                  stop installing an extension, on trial in the same way
  extension-import <archive>
                  an owner's build in a MICAUPD1 archive: installed as
                  extension-install does, or staged for the system a check
                  selected when it is for that system's kernel
  extension-drop <name> --kernel <id>
                  the system with that kernel runs without the extension,
                  as if its install were given --drop-extension
  install ... --extension <descriptor>
                  a build for the new system's kernel, its objects in the
                  install's --objects by digest, on the system's trial; a
                  system with a new kernel waits for a build of each
                  extension the running kernel runs
  install ... --drop-extension <name>
                  the new system's kernel runs without the extension

Owner certificates, which the kernel trusts driver extensions by:
  owner-certs     the enrolled certificates, and where each stands
  owner-cert-add <certificate> [--clock-synced] [--by <console|api|cli>] [--source <text>]
                  enrol a PEM or DER certificate (RSA of 2048 bits or more,
                  ECDSA on P-256 or P-384) from the next boot; --clock-synced
                  holds its validity period to the device's clock
  owner-cert-remove <sha256> [--by <console|api|cli>] [--source <text>]
                  stop trusting one from the next boot

Every command but update, factory-reset, help and version answers in JSON.

  --source <url>    the update root; source.url of /mica/config/updates.json,
                    else the image's update.source
  --channel <name>  the channel of a set; the one updates.json or the image
                    names for its kind, else general
  --max-bytes <n>   the download budget; source.maxBytes of updates.json,
                    else 500000000
  --reboot          reboot once done, instead of saying a reboot runs it
";

/// `mica-deploy <action> [<argument>...] [--<option> <value>...]`, each option
/// also as `--<option>=<value>`, and `--max-bytes` also before the action.
struct Cli {
    /// The workspace budget in bytes; the device's when not given.
    max_bytes: Option<u64>,
    command: Action,
}
enum Action {
    Help,
    Version,
    /// Check, fetch and install the newest the channel offers, or what an
    /// archive carries.
    Update {
        source: Option<String>,
        channel: Option<String>,
        /// An offline archive in place of the online source.
        archive: Option<PathBuf>,
        /// Only under the update policy `auto`, and never rebooting.
        auto: bool,
        reboot: bool,
    },
    /// Stage a factory reset for the next boot, cancel it, or finish one the
    /// runkit carried out at this boot.
    FactoryReset(ResetStep),
    Status,
    Probe,
    Discard,
    Booted,
    FailBoot,
    /// Fail a trial boot that is not confirmed in time, and reboot.
    TrialDeadline,
    FirmwareReadback {
        manifest: PathBuf,
        record: bool,
    },
    Gc,
    Confirm,
    Reject {
        id: String,
    },
    Rollback {
        reboot: bool,
    },
    Check {
        source: Option<String>,
    },
    Fetch {
        source: Option<String>,
    },
    Import {
        archive: PathBuf,
    },
    /// Read the catalog's line of a kind for a channel.
    SetCheck {
        kind: SetKind,
        source: Option<String>,
        channel: Option<String>,
        /// Select on this deployment's root rather than the running one.
        deployment: Option<PathBuf>,
    },
    /// Fetch the set the catalog offers a channel.
    SetFetch {
        kind: SetKind,
        source: Option<String>,
        channel: Option<String>,
        /// Select on this deployment's root rather than the running one.
        deployment: Option<PathBuf>,
    },
    Install {
        descriptor: PathBuf,
        objects: PathBuf,
        /// The core channel's latest set, fetched for this deployment.
        core_set: Option<PathBuf>,
        /// Driver extension descriptors for the deployment's kernel.
        extensions: Vec<PathBuf>,
        /// Driver extensions its kernel runs without.
        dropped: Vec<String>,
    },
    /// Publish a signed set beside the current one of its kind and start its
    /// trial. The kind is the one the set was signed as.
    SetInstall {
        set: PathBuf,
        objects: PathBuf,
    },
    ExtensionInstall {
        descriptor: PathBuf,
        objects: PathBuf,
    },
    ExtensionRemove {
        name: String,
        kernel: Option<String>,
    },
    /// Stage an owner's build from its archive, and take it.
    ExtensionImport {
        archive: PathBuf,
    },
    /// Stage that a system with the kernel `kernel` runs without `name`.
    ExtensionDrop {
        name: String,
        kernel: String,
    },
    OwnerCerts,
    OwnerCertAdd {
        certificate: PathBuf,
        /// The device's clock is known to be right: hold the validity period
        /// to it.
        clock_synced: bool,
        by: factory_reset::Requester,
        source: String,
    },
    OwnerCertRemove {
        sha256: String,
        by: factory_reset::Requester,
        source: String,
    },
}

/// Who asks for a recorded change (`--by`, `--source`), for `command` by
/// default.
fn requester(
    by: Option<String>,
    source: Option<String>,
    command: &str,
) -> Result<(factory_reset::Requester, String)> {
    let by = match by.as_deref() {
        None | Some("cli") => factory_reset::Requester::Cli,
        Some("console") => factory_reset::Requester::Console,
        Some("api") => factory_reset::Requester::Api,
        Some(other) => anyhow::bail!("--by {other}: console, api or cli"),
    };
    let source = source.unwrap_or_else(|| format!("mica-deploy {command}"));
    ensure!(
        source.len() <= 256 && !source.chars().any(char::is_control),
        "--source is at most 256 printable characters"
    );
    Ok((by, source))
}

/// An action's arguments: its options by name, then its positional
/// arguments in order. Each is taken once, and what is left over is refused.
/// The options that may be given more than once.
const REPEATABLE: &[&str] = &["extension", "drop-extension"];

struct Words {
    options: Vec<(String, Option<String>)>,
    positional: std::collections::VecDeque<String>,
}

/// What `factory-reset` does.
#[derive(Debug)]
enum ResetStep {
    Stage {
        reboot: bool,
        by: factory_reset::Requester,
        source: String,
    },
    Cancel,
    Finish,
}

impl Words {
    /// `flags` are the options that take no value.
    fn read(args: impl Iterator<Item = String>, flags: &[&str]) -> Result<Self> {
        let mut args = args.peekable();
        let mut words = Self {
            options: Vec::new(),
            positional: std::collections::VecDeque::new(),
        };
        while let Some(arg) = args.next() {
            let Some(option) = arg.strip_prefix("--") else {
                words.positional.push_back(arg);
                continue;
            };
            let (name, inline) = match option.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (option, None),
            };
            ensure!(
                REPEATABLE.contains(&name) || !words.options.iter().any(|(seen, _)| seen == name),
                "--{name} is given twice"
            );
            let value = if flags.contains(&name) {
                ensure!(inline.is_none(), "--{name} takes no value");
                None
            } else {
                Some(match inline {
                    Some(value) => value,
                    None => args
                        .next()
                        .with_context(|| format!("--{name} needs a value"))?,
                })
            };
            words.options.push((name.to_owned(), value));
        }
        Ok(words)
    }

    /// Every value of the repeatable option `name`, in order.
    fn options(&mut self, name: &str) -> Vec<String> {
        std::iter::from_fn(|| self.option(name)).collect()
    }

    fn option(&mut self, name: &str) -> Option<String> {
        let at = self.options.iter().position(|(seen, _)| seen == name)?;
        self.options.remove(at).1
    }

    fn required(&mut self, name: &str) -> Result<String> {
        self.option(name)
            .with_context(|| format!("--{name} is required"))
    }

    fn flag(&mut self, name: &str) -> bool {
        let at = self.options.iter().position(|(seen, _)| seen == name);
        at.map(|at| self.options.remove(at)).is_some()
    }

    fn argument(&mut self, what: &str) -> Result<String> {
        self.positional
            .pop_front()
            .with_context(|| format!("<{what}> is required"))
    }

    fn done(self) -> Result<()> {
        if let Some((name, _)) = self.options.first() {
            anyhow::bail!("unexpected option --{name}");
        }
        if let Some(arg) = self.positional.front() {
            anyhow::bail!("unexpected argument {arg:?}");
        }
        Ok(())
    }
}

/// What `--version` prints: `mica-deploy <upstream>`, the upstream part of the
/// package's declared version, compiled in as `MICA_PACKAGE_VERSION` by
/// `scripts/build/build-deb.sh`, or `unknown` without one. Not the crate's
/// version, which stays 0.0.0 (docs/mica-core.md 7.3).
fn version_line(embedded: Option<&str>) -> String {
    let version = embedded.map(str::trim).unwrap_or_default();
    let upstream = version
        .rsplit_once('-')
        .map_or(version, |(upstream, _)| upstream);
    format!(
        "mica-deploy {}",
        if upstream.is_empty() {
            "unknown"
        } else {
            upstream
        }
    )
}

impl Cli {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut args = args.into_iter();
        let mut max_bytes = None;
        let name = loop {
            let arg = args
                .next()
                .context("a command is required; mica-deploy help lists them")?;
            if arg == "-h" || arg == "--help" {
                break "help".to_owned();
            }
            if arg == "-V" || arg == "--version" {
                break "version".to_owned();
            }
            let Some(option) = arg.strip_prefix("--") else {
                break arg;
            };
            let value = match option.split_once('=') {
                Some(("max-bytes", value)) => value.to_owned(),
                None if option == "max-bytes" => {
                    args.next().context("--max-bytes needs a value")?
                }
                _ => anyhow::bail!("unexpected option --{option}"),
            };
            ensure!(max_bytes.is_none(), "--max-bytes is given twice");
            max_bytes = Some(value.parse().context("invalid --max-bytes")?);
        };
        let mut words = Words::read(
            args,
            &[
                "record",
                "reboot",
                "auto",
                "cancel",
                "finish",
                "clock-synced",
            ],
        )?;
        if let Some(value) = words.option("max-bytes") {
            ensure!(max_bytes.is_none(), "--max-bytes is given twice");
            max_bytes = Some(value.parse().context("invalid --max-bytes")?);
        }
        let kind = |words: &mut Words| -> Result<SetKind> { Ok(words.required("kind")?.parse()?) };
        let command = match name.as_str() {
            "help" => Action::Help,
            "version" => Action::Version,
            "update" => {
                let (source, channel) = (words.option("source"), words.option("channel"));
                let archive = words.option("archive").map(PathBuf::from);
                let (auto, reboot) = (words.flag("auto"), words.flag("reboot"));
                ensure!(
                    archive.is_none() || (source.is_none() && channel.is_none()),
                    "--archive takes no --source or --channel"
                );
                ensure!(
                    !auto || (archive.is_none() && !reboot),
                    "--auto takes no --archive or --reboot"
                );
                Action::Update {
                    source,
                    channel,
                    archive,
                    auto,
                    reboot,
                }
            }
            "factory-reset" => {
                let (cancel, finish, reboot) = (
                    words.flag("cancel"),
                    words.flag("finish"),
                    words.flag("reboot"),
                );
                let (by, source) = (words.option("by"), words.option("source"));
                if cancel || finish {
                    ensure!(
                        !(cancel && finish) && !reboot && by.is_none() && source.is_none(),
                        "--cancel and --finish take nothing else"
                    );
                    Action::FactoryReset(if cancel {
                        ResetStep::Cancel
                    } else {
                        ResetStep::Finish
                    })
                } else {
                    let (by, source) = requester(by, source, "factory-reset")?;
                    Action::FactoryReset(ResetStep::Stage { reboot, by, source })
                }
            }
            "status" => Action::Status,
            "owner-certs" => Action::OwnerCerts,
            "owner-cert-add" => {
                let certificate = words.argument("certificate")?.into();
                let clock_synced = words.flag("clock-synced");
                let (by, source) =
                    requester(words.option("by"), words.option("source"), "owner-cert-add")?;
                Action::OwnerCertAdd {
                    certificate,
                    clock_synced,
                    by,
                    source,
                }
            }
            "owner-cert-remove" => {
                let sha256 = words.argument("sha256")?;
                let (by, source) = requester(
                    words.option("by"),
                    words.option("source"),
                    "owner-cert-remove",
                )?;
                Action::OwnerCertRemove { sha256, by, source }
            }
            "probe" => Action::Probe,
            "discard" => Action::Discard,
            "booted" => Action::Booted,
            "fail-boot" => Action::FailBoot,
            "trial-deadline" => Action::TrialDeadline,
            "firmware-readback" => Action::FirmwareReadback {
                record: words.flag("record"),
                manifest: words
                    .positional
                    .pop_front()
                    .unwrap_or_else(|| "/mnt/data/meta/firmware.json".to_owned())
                    .into(),
            },
            "gc" => Action::Gc,
            "confirm" => Action::Confirm,
            "reject" => Action::Reject {
                id: words.argument("id")?,
            },
            "rollback" => Action::Rollback {
                reboot: words.flag("reboot"),
            },
            "check" => Action::Check {
                source: words.option("source"),
            },
            "fetch" => Action::Fetch {
                source: words.option("source"),
            },
            "import" => Action::Import {
                archive: words.argument("archive")?.into(),
            },
            "set-check" => Action::SetCheck {
                kind: kind(&mut words)?,
                source: words.option("source"),
                channel: words.option("channel"),
                deployment: words.option("deployment").map(PathBuf::from),
            },
            "set-fetch" => Action::SetFetch {
                kind: kind(&mut words)?,
                source: words.option("source"),
                channel: words.option("channel"),
                deployment: words.option("deployment").map(PathBuf::from),
            },
            "install" => Action::Install {
                descriptor: words.argument("descriptor")?.into(),
                objects: words.required("objects")?.into(),
                core_set: words.option("core-set").map(PathBuf::from),
                extensions: words
                    .options("extension")
                    .into_iter()
                    .map(PathBuf::from)
                    .collect(),
                dropped: words.options("drop-extension"),
            },
            "set-install" => Action::SetInstall {
                set: words.argument("set")?.into(),
                objects: words.required("objects")?.into(),
            },
            "extension-install" => Action::ExtensionInstall {
                descriptor: words.argument("descriptor")?.into(),
                objects: words.required("objects")?.into(),
            },
            "extension-remove" => Action::ExtensionRemove {
                name: words.argument("name")?,
                kernel: words.option("kernel"),
            },
            "extension-import" => Action::ExtensionImport {
                archive: words.argument("archive")?.into(),
            },
            "extension-drop" => Action::ExtensionDrop {
                name: words.argument("name")?,
                kernel: words.required("kernel")?,
            },
            _ => anyhow::bail!("unknown command {name:?}; mica-deploy help lists them"),
        };
        words.done()?;
        Ok(Self { max_bytes, command })
    }
}

/// The signed boot policy, as the runkit read it at boot.
type Policy = mica_deploy::boot::policy::BootPolicy;

fn receipt() -> Result<BootReceipt> {
    Ok(serde_json::from_slice(&read_bounded(
        Path::new("/run/mica/boot.json"),
        4096,
    )?)?)
}
fn command(program: &str, args: &[&str]) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait()? {
            let output = child.wait_with_output()?;
            ensure!(status.success(), "{program} failed: {status}");
            ensure!(output.stdout.len() <= 4096, "excessive command output");
            return Ok(String::from_utf8(output.stdout)?.trim().to_owned());
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("command timed out: {program}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}
/// Reboot or power off through the running root's init.
fn power(power: mica_deploy::power::Power) -> Result<()> {
    let root = Path::new("/");
    let (program, args) = mica_deploy::power::command(root, mica_deploy::power::init(root)?, power);
    command(&program.to_string_lossy(), args)?;
    Ok(())
}
fn remount(path: &str, mode: &str) -> Result<()> {
    command("/bin/mount", &["-o", &format!("remount,{mode}"), path])?;
    Ok(())
}
fn mount_device(text: &str, path: &str, filesystem: &str, writable: bool) -> Result<String> {
    Ok(mount_record(text, path, filesystem, writable)?.0)
}
/// The device number and source of the one mount at `path`, which must be of
/// `filesystem`'s root and, if `writable`, read-write.
fn mount_record(
    text: &str,
    path: &str,
    filesystem: &str,
    writable: bool,
) -> Result<(String, String)> {
    let found = text
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields.len() >= 10 && fields[4] == path).then_some(fields)
        })
        .collect::<Vec<_>>();
    ensure!(found.len() == 1, "shared storage unavailable: {path}");
    let fields = &found[0];
    ensure!(
        fields[3] == "/",
        "shared storage is a subdirectory bind: {path}"
    );
    let separator = fields
        .iter()
        .position(|field| *field == "-")
        .context("invalid mount record")?;
    ensure!(
        fields.get(separator + 1) == Some(&filesystem),
        "wrong filesystem: {path}"
    );
    if writable {
        ensure!(
            fields[5].split(',').any(|option| option == "rw"),
            "shared storage is read-only: {path}"
        );
    }
    let source = fields.get(separator + 2).context("invalid mount record")?;
    Ok((fields[2].to_string(), (*source).to_string()))
}
/// A UBIFS volume has no block device: its mount is bound to the volume by
/// its source, `ubiN:<volume>`.
fn ubifs_mount(text: &str, path: &str, source: &str, writable: bool) -> Result<()> {
    ensure!(
        mount_record(text, path, "ubifs", writable)?.1 == source,
        "mounted volume differs from authenticated boot policy: {path}"
    );
    Ok(())
}
fn require_mount(path: &str, filesystem: &str, writable: bool, number: u32) -> Result<PathBuf> {
    let device = mount_device(
        &std::fs::read_to_string("/proc/self/mountinfo")?,
        path,
        filesystem,
        writable,
    )?;
    partition(&sys_block(&device)?, number, path)
}
/// The DATA partition behind `/mnt/data`: the mount's own device, or on an
/// encrypted DATA the one partition under its crypt mapping.
fn data_partition(encrypted: bool, number: u32) -> Result<PathBuf> {
    if !encrypted {
        return require_mount("/mnt/data", "ext4", true, number);
    }
    let device = mount_device(
        &std::fs::read_to_string("/proc/self/mountinfo")?,
        "/mnt/data",
        "ext4",
        true,
    )?;
    let mapping = sys_block(&device)?;
    ensure!(
        std::fs::read_to_string(mapping.join("dm/name"))?.trim()
            == mica_deploy::data_crypt::runkit::MAPPING,
        "encrypted DATA is not mounted from its mapping"
    );
    let slaves = std::fs::read_dir(mapping.join("slaves"))?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        slaves.len() == 1,
        "the DATA mapping is not over one partition"
    );
    partition(&std::fs::canonicalize(&slaves[0])?, number, "/mnt/data")
}
/// `physical`, once it is partition `number`.
fn partition(physical: &Path, number: u32, path: &str) -> Result<PathBuf> {
    ensure!(
        std::fs::read_to_string(physical.join("partition"))?.trim() == number.to_string(),
        "wrong partition: {path}"
    );
    Ok(physical.to_path_buf())
}
/// The sysfs directory of the block device `major:minor`.
fn sys_block(device: &str) -> Result<PathBuf> {
    let (major, minor) = device.split_once(':').context("invalid mount device")?;
    ensure!(
        !major.is_empty()
            && !minor.is_empty()
            && major
                .bytes()
                .chain(minor.bytes())
                .all(|c| c.is_ascii_digit()),
        "invalid mount device"
    );
    Ok(std::fs::canonicalize(format!("/sys/dev/block/{device}"))?)
}

/// The product the running, dm-verity authenticated root was built as.
fn product() -> Result<String> {
    let text = read_bounded(Path::new(mica_deploy::components::PRODUCT_FILE), 4096)
        .with_context(|| format!("read {}", mica_deploy::components::PRODUCT_FILE))?;
    Ok(mica_deploy::components::device_product(
        &String::from_utf8(text)?,
    )?)
}

/// The features of the running root's product file.
fn features() -> Result<Vec<String>> {
    let text = read_bounded(Path::new(mica_deploy::components::PRODUCT_FILE), 4096)
        .with_context(|| format!("read {}", mica_deploy::components::PRODUCT_FILE))?;
    Ok(core_set::device_features(&String::from_utf8(text)?)?)
}

/// What the runkit composed this boot.
fn core_boot() -> Result<CoreBoot> {
    Ok(serde_json::from_slice(&read_bounded(
        Path::new(core_set::BOOT_FILE),
        4096,
    )?)?)
}

/// The running deployment, which the runkit authenticated and left in `/run`:
/// its root is what a set is selected on.
fn running_deployment(keys: &[[u8; 32]]) -> Result<mica_deploy::components::Deployment> {
    let envelope = read_bounded(Path::new("/run/mica/deployment.json"), 24576)?;
    Ok(mica_deploy::components::authenticate_deployment(
        &envelope, keys,
    )?)
}

/// The deployment whose root a set is selected on: the one `descriptor`
/// names, or the running one.
fn set_root(
    keys: &[[u8; 32]],
    descriptor: Option<&Path>,
) -> Result<mica_deploy::components::Deployment> {
    match descriptor {
        Some(path) => Ok(mica_deploy::components::authenticate_deployment(
            &read_bounded(path, 24576)?,
            keys,
        )?),
        None => running_deployment(keys),
    }
}

fn policy() -> Result<(Policy, Vec<[u8; 32]>)> {
    let policy: Policy = serde_json::from_slice(&read_bounded(
        Path::new("/run/mica/boot-policy.json"),
        4096,
    )?)?;
    match policy.board.storage {
        Storage::Gpt => ensure!(
            !policy.system_part_uuid.is_empty(),
            "missing SYSTEM binding"
        ),
        Storage::Ubi => ensure!(
            policy.system_part_uuid.is_empty() && policy.data_part_uuid.is_empty(),
            "partition binding on UBI storage"
        ),
    }
    policy.board.validate(&policy.identity.arch)?;
    let keys = policy
        .public_keys
        .iter()
        .map(|key| {
            let bytes = STANDARD.decode(key)?;
            ensure!(STANDARD.encode(&bytes) == *key, "noncanonical metadata key");
            bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid metadata key"))
        })
        .collect::<Result<_>>()?;
    Ok((policy, keys))
}

fn main() -> Result<()> {
    let result = execute();
    if let Err(error) = &result
        && error.is::<SharedDataFailure>()
    {
        std::fs::write("/run/mica/shared-data-failure", format!("{error:#}"))?;
    }
    result
}

fn execute() -> Result<()> {
    let cli = Cli::parse(
        std::env::args_os()
            .skip(1)
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| anyhow::anyhow!("an argument is not UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?,
    )?;
    if matches!(cli.command, Action::Help) {
        print!("{USAGE}");
        return Ok(());
    }
    if matches!(cli.command, Action::Version) {
        println!("{}", version_line(option_env!("MICA_PACKAGE_VERSION")));
        return Ok(());
    }
    let receipt = receipt().context("authenticated boot receipt is unavailable")?;
    let (policy, keys) = policy()?;
    let backend = policy.board.boot;
    ensure!(
        receipt.backend == backend,
        "boot receipt backend differs from signed policy"
    );
    // The deadline starts in the init's first stage, before the mounts the
    // init makes (the ESP on an OpenRC root): it opens the store only when
    // the deadline comes.
    if matches!(cli.command, Action::TrialDeadline) {
        ensure!(
            receipt.content_verified,
            "running content is not authenticated"
        );
        return trial_deadline(&policy, &receipt, &keys);
    }
    let store = open_store(&policy)?;
    if matches!(cli.command, Action::Booted) {
        ensure!(
            receipt.content_verified,
            "running content is not authenticated"
        );
        mica_deploy::deployments::valid_id(&receipt.deployment_id)?;
        println!("{}", receipt.deployment_id);
        return Ok(());
    }
    if matches!(cli.command, Action::OwnerCerts) {
        println!("{}", json!(owner_certs(&store, &policy)?));
        return Ok(());
    }
    if matches!(cli.command, Action::Status) {
        let features = features()?;
        let running = running_deployment(&keys)?;
        let sets = store.sets_status(
            &keys,
            &SetTarget {
                arch: &policy.identity.arch,
                features: &features,
                root: running.rootfs.facts(),
            },
            core_boot()?,
        )?;
        let mut status = json!({"boot":receipt,"state":store.effective_state()?,"deployments":store.describe(&keys)?,"sets":sets});
        if let Some(request) = factory_reset::staged(&store.system)? {
            let progress = factory_reset::progress(Path::new(factory_reset::PROGRESS))?
                .filter(|progress| progress.requested == request.requested);
            status["factoryReset"] = json!({
                "state": match progress {
                    None => "staged",
                    Some(progress) if progress.formatted => "formatted",
                    Some(_) => "degraded",
                },
                "deployment": request.deployment,
                "requested": request.requested,
            });
        }
        let extensions = mica_deploy::extensions::read_state(&store.system)?;
        let booted =
            mica_deploy::extensions::booted(Path::new(mica_deploy::extensions::BOOT_FILE))?;
        // What the kernel has not checked yet: it does at the next boot that
        // maps it.
        let unverified: Vec<&str> = extensions
            .ids()
            .into_iter()
            .filter(|id| {
                !booted
                    .as_ref()
                    .is_some_and(|record| record.extensions.iter().any(|e| e.id == *id))
            })
            .collect();
        let waits = match selected_system(&store)? {
            Some(selected)
                if !store
                    .entries()?
                    .iter()
                    .any(|e| e.id == selected.deployment_id) =>
            {
                waits_for_extension(&store, &receipt.kernel_id, &selected.kernel_id)?
            }
            _ => Vec::new(),
        };
        status["extensions"] = json!({
            "pendingVerification": unverified,
            "waitsForExtension": waits,
            "pending": extensions.pending,
            "pair": extensions.paired(),
            // A change alone has its own trial; a pair's is its deployment's.
            "attemptsLeft": extensions.pending_id().filter(|_| extensions.pair.is_none()).and_then(|id| {
                set_state::read_trial(&store.meta)
                    .filter(|trial| trial.kind == set_state::TrialKind::Extensions && trial.id == id)
                    .map(|trial| trial.attempts_left)
            }),
            "installed": extensions.builds,
            "boot": booted,
            "trust": mica_deploy::boot::trust::recorded(Path::new(mica_deploy::boot::trust::TRUST))?,
        });
        status["ownerCerts"] = json!(owner_certs(&store, &policy)?);
        if let BootBackend::Ubi { ubi } = &store.boot {
            status["ubi"] = mica_deploy::ubi::space(
                ubi.as_ref(),
                policy.board.reserves.system(),
                policy.board.ubi.as_ref().and_then(|u| u.store_reserve),
            )?;
        }
        println!("{status}");
        return Ok(());
    }
    ensure!(
        receipt.content_verified,
        "running content is not authenticated"
    );
    let _lock = store.lock()?;
    // The first command of the root after the runkit made DATA again
    // finishes the reset on SYSTEM; until then nothing that would change what
    // the reset keeps runs.
    let finished = finish_factory_reset(&store, backend, &receipt, &keys)?;
    if let Action::FactoryReset(ResetStep::Finish) = cli.command {
        println!(
            "{}",
            finished.unwrap_or_else(|| json!({ "finished": false }))
        );
        return Ok(());
    }
    if factory_reset::staged(&store.system)?.is_some()
        && matches!(
            cli.command,
            Action::Update { .. }
                | Action::Check { .. }
                | Action::Fetch { .. }
                | Action::Import { .. }
                | Action::Install { .. }
                | Action::SetCheck { .. }
                | Action::SetFetch { .. }
                | Action::SetInstall { .. }
                | Action::ExtensionInstall { .. }
                | Action::ExtensionRemove { .. }
                | Action::ExtensionImport { .. }
                | Action::ExtensionDrop { .. }
                | Action::OwnerCertAdd { .. }
                | Action::OwnerCertRemove { .. }
                | Action::Rollback { .. }
                | Action::Reject { .. }
                | Action::FirmwareReadback { record: true, .. }
        )
    {
        anyhow::bail!(
            "a factory reset is staged: reboot into it, or cancel it with mica-deploy factory-reset --cancel"
        );
    }
    // On a `ubi` board a fetch that cannot fit the objects it writes into the
    // store retires the fallback first, as installing would.
    let release = |incoming: &mica_deploy::components::Deployment| {
        writable(backend, true, || {
            store.release_fallback(&receipt, &keys, incoming)
        })
    };
    if let Action::FirmwareReadback { manifest, record } = &cli.command {
        let envelope = read_bounded(manifest, 6500)?;
        let firmware = mica_deploy::firmware::authenticate_firmware(&envelope, &keys)?;
        mica_deploy::firmware::admit_firmware(&firmware, &policy.identity, &policy.board)?;
        mica_deploy::firmware::verify_installed(&firmware, &store.boot)?;
        if *record {
            mica_deploy::deployments::atomic_write(
                Path::new("/mnt/data/meta/firmware.json"),
                &envelope,
            )?;
        }
        println!(
            "{}",
            json!({"firmwareId": firmware.id, "generation": firmware.generation, "readbackVerified": true, "receiptRecorded": record})
        );
        return Ok(());
    }
    if let Action::FactoryReset(ResetStep::Stage { reboot, by, source }) = cli.command {
        let runkit = read_bounded(Path::new(factory_reset::CAPABILITIES), 4096)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let version = match runkit {
            Some(value) if value["factoryReset"] == json!(true) => {
                value["factoryResetVersion"].as_u64().unwrap_or(1)
            }
            _ => anyhow::bail!("the booted runkit does not carry out a factory reset"),
        };
        let requested = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        if version < 2 {
            factory_reset::request(
                &store.meta,
                &factory_reset::Request {
                    v: 1,
                    requested,
                    by,
                    source,
                    deployment: None,
                },
            )?;
            return finish("factory reset staged: DATA is erased", reboot);
        }
        writable(backend, true, || {
            store.prepare_factory_reset(&receipt)?;
            factory_reset::stage(
                &store.system,
                &store.meta,
                &factory_reset::Request {
                    v: 2,
                    requested,
                    by,
                    source,
                    deployment: Some(receipt.deployment_id.clone()),
                },
            )
        })?;
        return finish(
            &format!(
                "factory reset staged: DATA is made again and the device returns to deployment {}",
                receipt.deployment_id
            ),
            reboot,
        );
    }
    if let Action::FactoryReset(ResetStep::Cancel) = cli.command {
        let cancelled = writable(backend, true, || factory_reset::unstage(&store.system))?;
        println!("{}", json!({ "cancelled": cancelled }));
        return Ok(());
    }
    if let Action::Update {
        source,
        channel,
        archive,
        auto,
        reboot,
    } = cli.command
    {
        require_workspace(policy.board.storage)?;
        let defaults = Defaults::read()?;
        if auto && !defaults.automatic {
            println!("automatic updates are off: the update policy is not auto");
            return Ok(());
        }
        let (product, features) = (product()?, features()?);
        if let Some(archive) = archive {
            ensure!(
                archive.symlink_metadata()?.is_file(),
                "archive is not a regular file"
            );
            let acquisition = Acquisition {
                root: "/mica/updates".into(),
                store: &store,
                keys: &keys,
                board: &policy.identity.board,
                arch: &policy.identity.arch,
                product: &product,
                max_bytes: Some(cli.max_bytes.unwrap_or(defaults.max_bytes)),
                release: Some(&release),
            };
            match acquisition.import_any(&mut std::fs::File::open(archive)?)? {
                Imported::Set(set) => {
                    let running = running_deployment(&keys)?;
                    writable(backend, true, || {
                        store.install_set(
                            &read_bounded(&set.path, set_state::MAX_ENVELOPE_BYTES)?,
                            &keys,
                            &SetTarget {
                                arch: &policy.identity.arch,
                                features: &features,
                                root: running.rootfs.facts(),
                            },
                            &set.objects,
                        )
                    })?;
                    return finish(
                        &format!("installed {} set {}", set.set_kind.as_str(), set.version),
                        reboot,
                    );
                }
                Imported::Deployment(system) => {
                    let envelope = read_bounded(&system.path, 24576)?;
                    let staged = with_staged(
                        &mica_deploy::components::authenticate_deployment(&envelope, &keys)?
                            .kernel
                            .id,
                        KernelExtensions::default(),
                    )?;
                    writable(backend, true, || {
                        store.install_with_extensions(
                            &envelope,
                            &keys,
                            &Target {
                                board: &policy.identity.board,
                                arch: &policy.identity.arch,
                                product: &product,
                                features: &features,
                            },
                            &system.objects,
                            &receipt,
                            None,
                            &staged,
                        )
                    })?;
                    return finish(&format!("installed system {}", system.version), reboot);
                }
                Imported::Extension(build) => {
                    if take_extension(&build, &store, &keys, &receipt, backend)?.is_none() {
                        println!(
                            "staged driver extension {} {} for the system update to kernel {}",
                            build.name, build.version, build.kernel
                        );
                        return Ok(());
                    }
                    return finish(
                        &format!(
                            "installed driver extension {} {}, on trial from the next boot",
                            build.name, build.version
                        ),
                        reboot,
                    );
                }
            }
        }
        let source = source.or(defaults.source.clone()).context(NO_SOURCE)?;
        let channel =
            channel.unwrap_or_else(|| defaults.channel(SetKind::Core.as_str()).to_owned());
        let acquisition = Acquisition {
            root: "/mica/updates".into(),
            store: &store,
            keys: &keys,
            board: &policy.identity.board,
            arch: &policy.identity.arch,
            product: &product,
            max_bytes: Some(cli.max_bytes.unwrap_or(defaults.max_bytes)),
            release: Some(&release),
        };
        acquisition.probe()?;
        let running = running_deployment(&keys)?;
        let on = |root| SetTarget {
            arch: &policy.identity.arch,
            features: &features,
            root,
        };
        // The core line first, as micad checks it: the smaller and more frequent
        // update. A core line this device cannot read never blocks the system
        // update that would mend it.
        let core = match acquisition.set_check(
            SetKind::Core,
            &source,
            &channel,
            &on(running.rootfs.facts()),
        ) {
            Ok(catalog) => catalog.selected,
            Err(error) => {
                eprintln!(
                    "mica-deploy: the core line could not be checked ({error:#}); checking the system"
                );
                None
            }
        };
        if let Some(selected) = core {
            let set = acquisition.set_fetch(selected)?;
            writable(backend, true, || {
                store.install_set(
                    &read_bounded(&set.path, set_state::MAX_ENVELOPE_BYTES)?,
                    &keys,
                    &on(running.rootfs.facts()),
                    &set.objects,
                )
            })?;
            return finish(
                &format!("installed core set {} ({})", set.version, set.channel),
                reboot,
            );
        }
        let Some(selected) = acquisition.check(&source)?.selected else {
            println!("up to date");
            return Ok(());
        };
        let system = acquisition.fetch(selected)?;
        // On `general`, the system takes the channel's latest set for its new
        // root with it; without one, its image's set serves.
        let core_set = if channel == GENERAL_CHANNEL {
            (|| -> Result<Option<Vec<u8>>> {
                let root = set_root(&keys, Some(&system.path))?;
                let catalog = acquisition.set_check(
                    SetKind::Core,
                    &source,
                    &channel,
                    &SetTarget {
                        arch: &policy.identity.arch,
                        features: &features,
                        root: root.rootfs.facts(),
                    },
                )?;
                let Some(selected) = catalog.selected else {
                    return Ok(None);
                };
                let set = acquisition.set_fetch(selected)?;
                Ok(Some(read_bounded(&set.path, set_state::MAX_ENVELOPE_BYTES)?))
            })()
            .unwrap_or_else(|error| {
                eprintln!(
                    "mica-deploy: the core set for the new system was not fetched ({error:#}); its image's set serves"
                );
                None
            })
        } else {
            None
        };
        let envelope = read_bounded(&system.path, 24576)?;
        let staged = with_staged(
            &mica_deploy::components::authenticate_deployment(&envelope, &keys)?
                .kernel
                .id,
            KernelExtensions::default(),
        )?;
        writable(backend, true, || {
            store.install_with_extensions(
                &envelope,
                &keys,
                &Target {
                    board: &policy.identity.board,
                    arch: &policy.identity.arch,
                    product: &product,
                    features: &features,
                },
                &system.objects,
                &receipt,
                core_set.as_deref(),
                &staged,
            )
        })?;
        return finish(&format!("installed system {}", system.version), reboot);
    }
    if matches!(
        cli.command,
        Action::Probe
            | Action::Discard
            | Action::Check { .. }
            | Action::Fetch { .. }
            | Action::Import { .. }
            | Action::ExtensionImport { .. }
            | Action::ExtensionDrop { .. }
            | Action::SetCheck { .. }
            | Action::SetFetch { .. }
    ) {
        require_workspace(policy.board.storage)?;
        let product = product()?;
        let max_bytes = match cli.command {
            Action::Discard => cli.max_bytes,
            _ => Some(or_device(cli.max_bytes, |device| Ok(device.max_bytes))?),
        };
        let acquisition = Acquisition {
            root: "/mica/updates".into(),
            store: &store,
            keys: &keys,
            board: &policy.identity.board,
            arch: &policy.identity.arch,
            product: &product,
            max_bytes,
            release: Some(&release),
        };
        let source = |given| or_device(given, |device| device.source.clone().context(NO_SOURCE));
        // What the selected system's kernel would wait for, and the system,
        // for `status` to answer the same until it is installed.
        let waits = |selected: Option<&mica_deploy::catalog::SelectedRelease>| {
            record_selected_system(
                &store,
                selected.map(|selected| SelectedSystem {
                    deployment_id: selected.deployment_id.clone(),
                    kernel_id: selected.deployment.kernel.id.clone(),
                }),
            )?;
            selected.map_or(Ok(Vec::new()), |selected| {
                waits_for_extension(&store, &receipt.kernel_id, &selected.deployment.kernel.id)
            })
        };
        let channel = |given, kind: SetKind| {
            or_device(given, |device| Ok(device.channel(kind.as_str()).to_owned()))
        };
        let result = match cli.command {
            Action::Probe => acquisition.probe()?,
            Action::Discard => json!({"removedFiles":acquisition.discard()?}),
            Action::Check { source: given } => {
                let catalog = acquisition.check(&source(given)?)?;
                let waits = waits(catalog.selected.as_ref())?;
                json!({"revision":catalog.checkpoint.revision,"selected":catalog.selected,
                    "waitsForExtension":waits})
            }
            Action::Fetch { source: given } => {
                let catalog = acquisition.check(&source(given)?)?;
                let waits = waits(catalog.selected.as_ref())?;
                match catalog.selected {
                    Some(selected) => {
                        let mut fetched = json!(acquisition.fetch(selected)?);
                        fetched["waitsForExtension"] = json!(waits);
                        fetched
                    }
                    None => serde_json::Value::Null,
                }
            }
            Action::Import { archive } => {
                ensure!(
                    archive.symlink_metadata()?.is_file(),
                    "archive is not a regular file"
                );
                json!(acquisition.import_any(&mut std::fs::File::open(archive)?)?)
            }
            Action::ExtensionImport { archive } => {
                ensure!(
                    archive.symlink_metadata()?.is_file(),
                    "archive is not a regular file"
                );
                let Imported::Extension(build) =
                    acquisition.import_any(&mut std::fs::File::open(archive)?)?
                else {
                    anyhow::bail!(
                        "the archive holds no driver extension; it was staged as import stages it"
                    );
                };
                let installed = take_extension(&build, &store, &keys, &receipt, backend)?;
                json!({"extension": build, "staged": installed.is_none(), "extensionId": installed})
            }
            Action::ExtensionDrop { name, kernel } => {
                acquisition.drop_extension(&name, &kernel)?;
                json!({"dropped": name, "kernel": kernel})
            }
            Action::SetCheck {
                kind,
                source: given,
                channel: named,
                deployment,
            } => {
                let (features, root) = (features()?, set_root(&keys, deployment.as_deref())?);
                let catalog = acquisition.set_check(
                    kind,
                    &source(given)?,
                    &channel(named, kind)?,
                    &SetTarget {
                        arch: &policy.identity.arch,
                        features: &features,
                        root: root.rootfs.facts(),
                    },
                )?;
                json!({"revision":catalog.checkpoint.revision,"selected":catalog.selected,
                    "waitsForSystem":catalog.waits_for_system})
            }
            Action::SetFetch {
                kind,
                source: given,
                channel: named,
                deployment,
            } => {
                let (features, root) = (features()?, set_root(&keys, deployment.as_deref())?);
                let catalog = acquisition.set_check(
                    kind,
                    &source(given)?,
                    &channel(named, kind)?,
                    &SetTarget {
                        arch: &policy.identity.arch,
                        features: &features,
                        root: root.rootfs.facts(),
                    },
                )?;
                match catalog.selected {
                    Some(selected) => json!(acquisition.set_fetch(selected)?),
                    None => serde_json::Value::Null,
                }
            }
            _ => unreachable!(),
        };
        println!("{result}");
        return Ok(());
    }
    let booted_core = core_boot()?;
    let booted_trial =
        mica_deploy::extensions::booted(Path::new(mica_deploy::extensions::BOOT_FILE))?
            .and_then(|record| record.trial);
    // Confirming a boot settles what is on trial, which writes SYSTEM.
    let install = matches!(
        cli.command,
        Action::Install { .. }
            | Action::Gc
            | Action::SetInstall { .. }
            | Action::ExtensionInstall { .. }
            | Action::ExtensionRemove { .. }
            | Action::OwnerCertAdd { .. }
            | Action::OwnerCertRemove { .. }
    ) || (matches!(cli.command, Action::Confirm)
        && (store.sets_need_settling(&receipt.deployment_id, &booted_core)?
            || store.extensions_need_settling(
                &receipt.deployment_id,
                booted_trial.as_ref(),
                &keys,
            )?));
    let reboot = matches!(cli.command, Action::Rollback { reboot: true });
    let result = writable(backend, install, || match cli.command {
        Action::Confirm => {
            let state = store.confirm(&receipt)?;
            // After the deployment: the health gate's verdict is on the boot
            // as a whole, and a deployment that could not be confirmed
            // confirms nothing composed over it.
            // The answer is the deployment state; `status` reports the sets.
            store.settle_sets(&receipt.deployment_id, &booted_core, &keys)?;
            store.settle_extensions(&receipt.deployment_id, booted_trial.as_ref(), &keys)?;
            Ok(json!(state))
        }
        Action::FailBoot => fail_boot(&store, &receipt, &booted_core, booted_trial.as_ref()),
        Action::Reject { id } => store.reject(&id).map(|value| json!(value)),
        Action::Rollback { .. } => store.rollback(&receipt).map(|value| json!(value)),
        Action::Install {
            descriptor,
            objects,
            core_set,
            extensions,
            dropped,
        } => {
            let envelope = read_bounded(&descriptor, 24576)?;
            let descriptors = extensions
                .iter()
                .map(|path| {
                    read_bounded(path, mica_deploy::driver_ext::MAX_DESCRIPTOR_BYTES as u64)
                })
                .collect::<std::io::Result<Vec<_>>>()?;
            let given = with_staged(
                &mica_deploy::components::authenticate_deployment(&envelope, &keys)?
                    .kernel
                    .id,
                KernelExtensions {
                    descriptors,
                    dropped,
                    staged: None,
                },
            )?;
            store
                .install_with_extensions(
                    &envelope,
                    &keys,
                    &Target {
                        board: &policy.identity.board,
                        arch: &policy.identity.arch,
                        product: &product()?,
                        features: &features()?,
                    },
                    &objects,
                    &receipt,
                    core_set
                        .map(|path| read_bounded(&path, set_state::MAX_ENVELOPE_BYTES))
                        .transpose()?
                        .as_deref(),
                    &given,
                )
                .map(|value| json!(value))
        }
        Action::Gc => {
            let removed = store.collect(&receipt, &keys)?;
            let extensions = store.collect_extensions(&booted_extensions()?, &keys)?;
            Ok(json!({"removedFiles": removed, "removedExtensions": extensions}))
        }
        Action::ExtensionInstall {
            descriptor,
            objects,
        } => {
            let id = store.install_extension(
                &read_bounded(
                    &descriptor,
                    mica_deploy::driver_ext::MAX_DESCRIPTOR_BYTES as u64,
                )?,
                &objects.join("ext.img"),
                &objects.join("ext.roothash.p7s"),
                &keys,
                &receipt.deployment_id,
            )?;
            store.collect_extensions(&booted_extensions()?, &keys)?;
            Ok(json!({ "extensionId": id }))
        }
        Action::ExtensionRemove { name, kernel } => {
            let removed =
                store.remove_extension(&name, kernel.as_deref(), &keys, &receipt.deployment_id)?;
            let collected = store.collect_extensions(&booted_extensions()?, &keys)?;
            Ok(json!({ "removed": removed, "removedExtensions": collected }))
        }
        Action::OwnerCertAdd {
            certificate,
            clock_synced,
            by,
            source,
        } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let sha256 = mica_deploy::owner_certs::add(
                &store.system,
                &read_bounded(&certificate, 65536)?,
                clock_synced.then(|| i64::try_from(now).unwrap_or(i64::MAX)),
                now,
                by,
                &source,
            )?;
            Ok(json!({
                "sha256": sha256,
                "applies": "next-boot",
                "warning": (!clock_synced).then_some(mica_deploy::owner_certs::UNCHECKED_VALIDITY),
            }))
        }
        Action::OwnerCertRemove { sha256, by, source } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let removed =
                mica_deploy::owner_certs::remove(&store.system, &sha256, now, by, &source)?;
            Ok(json!({ "removed": removed, "applies": "next-boot" }))
        }
        Action::SetInstall { set, objects } => store
            .install_set(
                &read_bounded(&set, set_state::MAX_ENVELOPE_BYTES)?,
                &keys,
                &SetTarget {
                    arch: &policy.identity.arch,
                    features: &features()?,
                    root: running_deployment(&keys)?.rootfs.facts(),
                },
                &objects,
            )
            .map(|value| json!(value)),
        Action::Help
        | Action::Version
        | Action::Update { .. }
        | Action::FactoryReset(_)
        | Action::Status
        | Action::OwnerCerts
        | Action::Probe
        | Action::Discard
        | Action::Booted
        | Action::TrialDeadline
        | Action::FirmwareReadback { .. }
        | Action::Check { .. }
        | Action::Fetch { .. }
        | Action::Import { .. }
        | Action::ExtensionImport { .. }
        | Action::ExtensionDrop { .. }
        | Action::SetCheck { .. }
        | Action::SetFetch { .. } => unreachable!(),
    })?;
    println!("{}", serde_json::to_string(&result)?);
    if reboot {
        power(Power::Reboot)?;
    }
    Ok(())
}

/// The acquisition workspace.
const UPDATES: &str = "/mica/updates";

/// The system the last `check` or `fetch` selected, in DATA's `meta/`.
const SELECTED_SYSTEM: &str = "selected-system.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SelectedSystem {
    deployment_id: String,
    kernel_id: String,
}

fn record_selected_system(store: &DeploymentStore, selected: Option<SelectedSystem>) -> Result<()> {
    let path = store.meta.join(SELECTED_SYSTEM);
    match selected {
        Some(selected) => {
            mica_deploy::deployments::atomic_write(&path, &serde_json::to_vec(&selected)?)
        }
        None if path.symlink_metadata().is_ok() => Ok(std::fs::remove_file(&path)?),
        None => Ok(()),
    }
}

/// What a system with `kernel` waits for: the extensions the `running`
/// kernel runs with no build for `kernel`, installed or staged by an archive,
/// and not dropped.
fn waits_for_extension(
    store: &DeploymentStore,
    running: &str,
    kernel: &str,
) -> Result<Vec<mica_deploy::deployments::Wait>> {
    let root = Path::new(UPDATES);
    let staged = mica_deploy::acquisition::staged_extension_names(root, kernel)?;
    let dropped = mica_deploy::acquisition::staged_drops(root, kernel)?;
    Ok(store
        .waits_for_extension(running, kernel)?
        .into_iter()
        .filter(|wait| !staged.contains(&wait.name) && !dropped.contains(&wait.name))
        .collect())
}

/// What a system update with `kernel` takes beside the builds and drops
/// `given`: those staged in the workspace for that kernel, whose objects are
/// the workspace's, a drop only where no build of the extension is taken.
fn with_staged(kernel: &str, mut given: KernelExtensions) -> Result<KernelExtensions> {
    let root = Path::new(UPDATES);
    given.staged = Some(root.join("verified/objects"));
    for staged in mica_deploy::acquisition::staged_extensions(root, kernel)? {
        if !given.descriptors.contains(&staged) {
            given.descriptors.push(staged);
        }
    }
    let built: std::collections::BTreeSet<String> = given
        .descriptors
        .iter()
        .filter_map(|bytes| mica_deploy::driver_ext::parse_descriptor(bytes).ok())
        .map(|extension| extension.descriptor.name)
        .collect();
    for name in mica_deploy::acquisition::staged_drops(root, kernel)? {
        if !built.contains(&name) && !given.dropped.contains(&name) {
            given.dropped.push(name);
        }
    }
    Ok(given)
}

/// Take a build an archive staged: one for the kernel of the system a check
/// selected stays staged for that system's install, which takes it; any
/// other is installed as a change. Answers the change's id once installed.
fn take_extension(
    build: &mica_deploy::acquisition::ReadyExtension,
    store: &DeploymentStore,
    keys: &[[u8; 32]],
    receipt: &BootReceipt,
    backend: BootKind,
) -> Result<Option<String>> {
    if build.kernel != receipt.kernel_id
        && selected_system(store)?.is_some_and(|selected| selected.kernel_id == build.kernel)
    {
        return Ok(None);
    }
    let descriptor = read_bounded(
        &build.path,
        mica_deploy::driver_ext::MAX_DESCRIPTOR_BYTES as u64,
    )?;
    let extension = mica_deploy::driver_ext::parse_descriptor(&descriptor)?;
    let content = &extension.descriptor.content;
    writable(backend, true, || {
        let id = store.install_extension(
            &descriptor,
            &build.objects.join(&content.image.sha256),
            &build.objects.join(&content.signature.sha256),
            keys,
            &receipt.deployment_id,
        )?;
        store.collect_extensions(&booted_extensions()?, keys)?;
        Ok(Some(id))
    })
}

/// The system the last check selected, if any reads.
fn selected_system(store: &DeploymentStore) -> Result<Option<SelectedSystem>> {
    let path = store.meta.join(SELECTED_SYSTEM);
    if path.symlink_metadata().is_err() {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&read_bounded(&path, 4096)?).ok())
}

/// The enrolled owner certificates, each as it stands against this boot.
fn owner_certs(
    store: &DeploymentStore,
    policy: &Policy,
) -> Result<Vec<mica_deploy::owner_certs::Enrolled>> {
    mica_deploy::owner_certs::list(
        &store.system,
        mica_deploy::boot::trust::recorded(Path::new(mica_deploy::boot::trust::TRUST))?.as_ref(),
        policy
            .product
            .owner_enrolment
            .require_physical_confirmation
            .then(|| mica_deploy::boot::trust::confirmed(&store.meta))
            .as_ref(),
    )
}

/// The driver extensions this boot mapped, which a collection keeps.
fn booted_extensions() -> Result<std::collections::BTreeSet<String>> {
    Ok(
        mica_deploy::extensions::booted(Path::new(mica_deploy::extensions::BOOT_FILE))?
            .map(|record| record.mapped())
            .unwrap_or_default(),
    )
}

/// Why a check has nowhere to look.
const NO_SOURCE: &str =
    "no update source: pass --source <url>, or set source.url in /mica/config/updates.json";

/// `given`, or what the device's configuration says.
fn or_device<T>(given: Option<T>, pick: impl FnOnce(&Defaults) -> Result<T>) -> Result<T> {
    match given {
        Some(value) => Ok(value),
        None => pick(&Defaults::read()?),
    }
}

/// Run `change` with SYSTEM writable when `system` says and, on a UEFI board,
/// the ESP, and both read-only again after, whatever `change` returned.
fn writable<T>(backend: BootKind, system: bool, change: impl FnOnce() -> Result<T>) -> Result<T> {
    if system {
        remount("/mnt/system", "rw")?;
    }
    if backend == BootKind::Uefi
        && let Err(error) = remount("/boot", "rw")
    {
        if system {
            remount("/mnt/system", "ro")?;
        }
        return Err(error);
    }
    let result = change();
    let esp_sync = if backend == BootKind::Uefi {
        remount("/boot", "ro")
    } else {
        Ok(())
    };
    let system_sync = if system {
        remount("/mnt/system", "ro")
    } else {
        Ok(())
    };
    esp_sync?;
    system_sync?;
    result
}

/// Finish the factory reset the runkit carried out at this boot, if there is
/// one to finish (`docs/mica-core.md` 3.7): the store keeps the running
/// deployment and its core set alone, the record goes to DATA, and the
/// request on SYSTEM is removed last. The caller holds the transaction lock.
fn finish_factory_reset(
    store: &DeploymentStore,
    backend: BootKind,
    receipt: &BootReceipt,
    keys: &[[u8; 32]],
) -> Result<Option<serde_json::Value>> {
    let Some(request) = factory_reset::staged(&store.system)? else {
        // A finish or a staging interrupted once the request was gone leaves
        // the rest of the reset's directory.
        if store
            .system
            .join(factory_reset::SYSTEM_DIR)
            .symlink_metadata()
            .is_ok()
        {
            writable(backend, true, || factory_reset::unstage(&store.system))?;
        }
        return Ok(None);
    };
    let Some(progress) = factory_reset::progress(Path::new(factory_reset::PROGRESS))? else {
        return Ok(None);
    };
    ensure!(
        request.requested == progress.requested
            && request.deployment.as_deref() == Some(receipt.deployment_id.as_str()),
        "the factory reset carried out is not the one staged"
    );
    let removed = writable(backend, true, || store.finish_factory_reset(receipt, keys))?;
    let completed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    factory_reset::record(
        &store.meta,
        &factory_reset::Done {
            v: 2,
            requested: request.requested,
            by: request.by,
            source: request.source,
            completed,
            unremoved: progress.unremoved,
            formatted: Some(progress.formatted),
        },
    )?;
    writable(backend, true, || factory_reset::unstage(&store.system))?;
    Ok(Some(json!({
        "finished": true,
        "formatted": progress.formatted,
        "removed": removed,
    })))
}

/// Say what an update installed, which runs from the next boot, and reboot
/// when asked to.
/// What a failed boot does to the store. A boot that failed with a set or an
/// extension change alone on trial is that trial's failure, and the trial has
/// already paid for it: the deployment is kept.
fn fail_boot(
    store: &DeploymentStore,
    receipt: &BootReceipt,
    core: &CoreBoot,
    trial: Option<&mica_deploy::extensions::BootTrial>,
) -> Result<serde_json::Value> {
    if core.pending && !core.paired {
        return Ok(json!({"retired": false, "setTrial": "core"}));
    }
    if trial.is_some_and(|trial| !trial.paired) {
        return Ok(json!({"retired": false, "setTrial": "extensions"}));
    }
    store
        .fail_boot(receipt)
        .map(|retired| json!({"retired": retired}))
}

/// How long the deadline waits for a transaction that holds the store, such
/// as a confirm settling the trial.
const DEADLINE_LOCK_WAIT: Duration = Duration::from_secs(600);

/// Fail a trial boot that is not confirmed within the board's `confirmS`
/// seconds of uptime (`docs/mica-core.md` 6.5): fail-boot, then a reboot, which spends
/// one of the trial's tries. A boot with nothing on trial, or one confirmed
/// in time, is left alone however slow it is. As the health gate's failure
/// path, a fallback that cannot be recorded powers off. A store that cannot be
/// reached at the deadline (DATA, or the ESP a boot that hung never mounted)
/// is not written at all: the boot is rebooted, as every try of a
/// trial is spent before the root starts (the loader's counter for a
/// deployment, the runkit's on DATA for a set or extension change), so the
/// trial still runs out and falls back.
///
/// It starts before the init mounts anything: whether the boot is on trial
/// comes from what the loader and the runkit left ([`boot_tries`]), and the
/// store is opened only at the deadline.
fn trial_deadline(policy: &Policy, receipt: &BootReceipt, keys: &[[u8; 32]]) -> Result<()> {
    let confirm_s = policy.board.watchdog().confirm_s();
    let core = core_boot()?;
    let trial = mica_deploy::extensions::booted(Path::new(mica_deploy::extensions::BOOT_FILE))?
        .and_then(|record| record.trial);
    if !boot_tries(policy, receipt, &core, trial.is_some())? {
        println!("{}", json!({"trial": false}));
        return Ok(());
    }
    say(&format!(
        "mica-deploy: this boot is on trial; it is failed unless confirmed within {confirm_s}s of boot"
    ));
    let deadline = Duration::from_secs(confirm_s.into());
    loop {
        let up = uptime()?;
        if up >= deadline {
            break;
        }
        thread::sleep(deadline - up);
    }
    let store = match open_store(policy) {
        Ok(store) => store,
        Err(error) if error.is::<SharedDataFailure>() => return unreachable(error),
        Err(error) if policy.board.boot == BootKind::Uefi && !mount_point("/boot")? => {
            return unreachable(error.context("the ESP is not mounted"));
        }
        Err(error) => return Err(error),
    };
    let on_trial = || store.on_trial(&receipt.deployment_id, &core, trial.as_ref(), keys);
    let waited = Instant::now();
    let lock = loop {
        match store.lock() {
            Ok(lock) => break lock,
            Err(error) if error.is::<SharedDataFailure>() => return unreachable(error),
            Err(_) if waited.elapsed() < DEADLINE_LOCK_WAIT => {
                thread::sleep(Duration::from_secs(1))
            }
            Err(error) => return Err(error),
        }
    };
    if !on_trial()? {
        println!("{}", json!({"trial": false, "confirmed": true}));
        return Ok(());
    }
    say(&format!(
        "mica-deploy: the trial was not confirmed within {confirm_s}s; failing the boot"
    ));
    let recorded = writable(policy.board.boot, false, || {
        fail_boot(&store, receipt, &core, trial.as_ref())
    });
    // Nothing more is written: the store and its lock go before the reboot is
    // asked for, so the shutdown finds no holder on DATA.
    drop(lock);
    drop(store);
    match recorded {
        Ok(failed) => {
            say(&failed.to_string());
            deadline_power(Power::Reboot)
        }
        Err(error) if error.is::<SharedDataFailure>() => unreachable(error),
        Err(error) => power_off(error),
    }
}

/// The kernel log, where the deadline's lines go.
const KMSG: &str = "/dev/kmsg";

/// One of the deadline's lines, as a notice in the kernel log tagged
/// `mica-trial-deadline:` (as the OpenRC script tags what it forwards). The
/// kernel puts it on the console as it is written, so a line that announces a
/// reboot is there before the reboot is asked for; through the journal it
/// could still be on its way when the shutdown stops whatever copies it to the
/// console. Without the kernel log (a test, a process that is not root), it
/// goes to stderr.
fn say(line: &str) {
    if !say_to(Path::new(KMSG), line) {
        eprintln!("{line}");
    }
}

/// Write `line` as one notice record to the kernel log at `kmsg`; whether it
/// was written.
fn say_to(kmsg: &Path, line: &str) -> bool {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .open(kmsg)
        .and_then(|mut kmsg| kmsg.write_all(format!("<5>mica-trial-deadline: {line}\n").as_bytes()))
        .is_ok()
}

/// How long the deadline leaves an init that is taking the machine down
/// before it does so itself: longer than an orderly shutdown takes.
const INIT_GRACE: Duration = Duration::from_secs(300);

/// How long openrc-init has to begin a shutdown it was asked for.
const OPENRC_BEGIN: Duration = Duration::from_secs(15);

/// OpenRC's record of its runlevel: `openrc reboot|shutdown` writes
/// `shutdown` here before it stops anything; while a runlevel starts it holds
/// that runlevel.
const OPENRC_SOFTLEVEL: &str = "/run/openrc/softlevel";

/// Reboot or power off for the deadline: through the init and, if the init
/// has not stopped this process within [`INIT_GRACE`], through the kernel
/// after a sync. openrc-init takes a request only between runlevels, so on a
/// boot hung inside one `openrc-shutdown` is never acted on: an OpenRC that
/// has not begun its shutdown within [`OPENRC_BEGIN`] is stuck, and the
/// kernel reboots at once.
fn deadline_power(what: Power) -> Result<()> {
    let openrc = mica_deploy::power::init(Path::new("/"))? == mica_deploy::power::Init::Openrc;
    if let Err(error) = power(what) {
        say(&format!(
            "mica-deploy: the init refused the request ({error:#})"
        ));
    }
    if openrc && !openrc_going_down() {
        say(&format!(
            "mica-deploy: openrc-init has not begun the shutdown within {}s, it is inside a runlevel; the kernel does",
            OPENRC_BEGIN.as_secs()
        ));
    } else {
        thread::sleep(INIT_GRACE);
        say(&format!(
            "mica-deploy: the init did not finish within {}s; the kernel does",
            INIT_GRACE.as_secs()
        ));
    }
    rustix::fs::sync();
    rustix::system::reboot(match what {
        Power::Reboot => rustix::system::RebootCommand::Restart,
        Power::PowerOff => rustix::system::RebootCommand::PowerOff,
    })?;
    Ok(())
}

/// Whether OpenRC begins its shutdown within [`OPENRC_BEGIN`].
fn openrc_going_down() -> bool {
    let started = Instant::now();
    loop {
        if std::fs::read_to_string(OPENRC_SOFTLEVEL).is_ok_and(|level| level.trim() == "shutdown") {
            return true;
        }
        if started.elapsed() >= OPENRC_BEGIN {
            return false;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// A trial boot past its deadline whose store cannot be reached: reboot
/// without recording; the try is already spent.
fn unreachable(error: anyhow::Error) -> Result<()> {
    say(&format!(
        "mica-deploy: the store cannot be reached ({error:#}); rebooting without recording, the try is already spent"
    ));
    deadline_power(Power::Reboot)?;
    Err(error)
}

/// Whether this boot tries something a confirm has not settled, from what the
/// loader and the runkit left before the init ran, so that nothing the init
/// mounts is needed: the core set the runkit composed while it is pending
/// (`/run/mica/core.json`), the extension change it mapped (`trial`, from
/// `/run/mica/extensions.json`), or a counted entry of the deployment. On
/// UEFI the last is the loader's `LoaderBootCountPath`, which systemd-boot
/// sets exactly when it counted the entry it boots; the ESP's entries are
/// read only at the deadline. A FIT or UBI board's records are on its raw
/// boot partition or in UBI volumes, which the runkit's SYSTEM and DATA
/// mounts make reachable before the init: they are read now.
fn boot_tries(
    policy: &Policy,
    receipt: &BootReceipt,
    core: &CoreBoot,
    trial: bool,
) -> Result<bool> {
    if core.pending || trial {
        return Ok(true);
    }
    match policy.board.boot {
        BootKind::Uefi => {
            ensure!(
                Path::new(mica_deploy::boot::ENTRY_SELECTED_VARIABLE).exists(),
                "the loader's variables cannot be read"
            );
            match std::fs::read(mica_deploy::boot::BOOT_COUNT_VARIABLE) {
                Ok(bytes) => {
                    ensure!(
                        mica_deploy::boot::counted_entry(&bytes)? == receipt.deployment_id,
                        "the loader counted another deployment's entry"
                    );
                    Ok(true)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            }
        }
        BootKind::UbootFit => Ok(open_store(policy)?
            .entries()?
            .iter()
            .any(|entry| entry.id == receipt.deployment_id && entry.tries_left.is_some())),
    }
}

/// The time since boot, suspend included.
fn uptime() -> Result<Duration> {
    let text = std::fs::read_to_string("/proc/uptime")?;
    let seconds: f64 = text
        .split_whitespace()
        .next()
        .context("empty /proc/uptime")?
        .parse()?;
    Ok(Duration::from_secs_f64(seconds))
}

/// A failed boot whose fallback cannot be recorded needs recovery: power off
/// rather than boot it again.
fn power_off(error: anyhow::Error) -> Result<()> {
    say(&format!(
        "mica-deploy: cannot record the failed boot ({error:#}); recovery required, powering off"
    ));
    deadline_power(Power::PowerOff)?;
    Err(error)
}

fn finish(what: &str, reboot: bool) -> Result<()> {
    if !reboot {
        println!("{what}; reboot to run it (or run again with --reboot)");
        return Ok(());
    }
    println!("{what}; rebooting");
    power(Power::Reboot)?;
    Ok(())
}

/// The deployment store on the boot medium the policy states, with SYSTEM,
/// DATA and, on UEFI, the ESP at `/boot` held to it.
fn open_store(policy: &Policy) -> Result<DeploymentStore> {
    let boot = match &policy.board.ubi {
        Some(ubi) => {
            let ubi = SysUbi::attached(&ubi.mtd)?;
            let table = std::fs::read_to_string("/proc/self/mountinfo")?;
            let number = ubi.number();
            ubifs_mount(&table, "/mnt/system", &format!("ubi{number}:system"), false)?;
            ubifs_mount(&table, "/mnt/data", &format!("ubi{number}:data"), true)
                .context(SharedDataFailure)?;
            BootBackend::Ubi {
                ubi: std::sync::Arc::new(ubi),
            }
        }
        None => gpt_storage(policy)?,
    };
    Ok(
        DeploymentStore::new("/mnt/system".into(), boot, "/mnt/data/meta".into())
            .with_reserves(policy.board.reserves)
            .with_boot_trust(policy.board.boot_trust)
            .with_staged("/mica/updates/verified".into()),
    )
}

/// Whether anything is mounted at `path`.
fn mount_point(path: &str) -> Result<bool> {
    Ok(std::fs::read_to_string("/proc/self/mountinfo")?
        .lines()
        .any(|line| line.split_whitespace().nth(4) == Some(path)))
}

/// The boot medium of a `gpt` board, with SYSTEM and DATA mounted from the
/// partitions its policy binds.
fn gpt_storage(policy: &Policy) -> Result<BootBackend> {
    let partitions = policy.board.gpt_partitions()?;
    let system = require_mount("/mnt/system", "ext4", false, partitions.system)?;
    let boot = match policy.board.boot {
        BootKind::Uefi => {
            let esp = require_mount("/boot", "vfat", false, partitions.boot)?;
            ensure!(
                system.parent() == esp.parent(),
                "ESP and SYSTEM are on different disks"
            );
            BootBackend::Uefi {
                esp: "/boot".into(),
            }
        }
        BootKind::UbootFit => BootBackend::Fit {
            layout: policy
                .board
                .records
                .context("FIT boot records absent from the boot policy")?,
            firmware: mica_deploy::deployments::boot_partition(&system, &policy.board)?,
        },
    };
    let data_check = (|| -> Result<()> {
        let data = data_partition(policy.data_encryption.is_some(), partitions.data)?;
        ensure!(
            system.parent() == data.parent(),
            "DATA and SYSTEM are on different disks"
        );
        let node = data
            .file_name()
            .context("missing DATA device")?
            .to_str()
            .context("invalid DATA device")?;
        ensure!(
            command(
                "/sbin/blkid",
                &["-s", "PARTUUID", "-o", "value", &format!("/dev/{node}")]
            )? == policy.data_part_uuid.to_ascii_lowercase(),
            "DATA differs from authenticated boot policy"
        );
        Ok(())
    })();
    data_check.context(SharedDataFailure)?;
    let node = system
        .file_name()
        .context("missing SYSTEM device")?
        .to_str()
        .context("invalid SYSTEM device")?;
    ensure!(
        command(
            "/sbin/blkid",
            &["-s", "PARTUUID", "-o", "value", &format!("/dev/{node}")]
        )? == policy.system_part_uuid.to_ascii_lowercase(),
        "mounted SYSTEM differs from authenticated boot policy"
    );
    Ok(boot)
}

fn require_workspace(storage: Storage) -> Result<()> {
    let table = std::fs::read_to_string("/proc/self/mountinfo")?;
    let filesystem = match storage {
        Storage::Gpt => "ext4",
        Storage::Ubi => "ubifs",
    };
    let data = mount_device(&table, "/mnt/data", filesystem, true)?;
    let mut namespace = None;
    for line in table.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        if fields[4] == "/mica" {
            ensure!(
                namespace.is_none()
                    && fields[2] == data
                    && fields[3] == "/mica"
                    && fields[5].split(',').any(|option| option == "rw"),
                "invalid DATA namespace binding"
            );
            namespace = Some(());
        }
        ensure!(
            fields[4] != "/mica/updates" && !fields[4].starts_with("/mica/updates/"),
            "unexpected mount in update workspace"
        );
    }
    ensure!(namespace.is_some(), "DATA namespace is not mounted");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Action, Cli, ResetStep, SetKind, factory_reset, mount_device, say_to, ubifs_mount,
        version_line,
    };
    use std::path::Path;

    fn parse(line: &str) -> anyhow::Result<Cli> {
        Cli::parse(line.split_whitespace().map(str::to_owned))
    }

    /// A deadline line is one tagged notice record, written before the
    /// caller goes on; without a kernel log the caller is told.
    #[test]
    fn a_deadline_line_is_one_notice_record_in_the_kernel_log() {
        let dir = tempfile::tempdir().unwrap();
        let kmsg = dir.path().join("kmsg");
        std::fs::write(&kmsg, "").unwrap();
        assert!(say_to(
            &kmsg,
            "mica-deploy: the trial was not confirmed within 120s; failing the boot"
        ));
        assert_eq!(
            std::fs::read_to_string(&kmsg).unwrap(),
            "<5>mica-trial-deadline: mica-deploy: the trial was not confirmed within 120s; failing the boot\n"
        );
        assert!(!say_to(&dir.path().join("absent/kmsg"), "x"));
    }

    #[test]
    fn the_command_lines_its_callers_run_parse() {
        assert!(matches!(parse("status").unwrap().command, Action::Status));
        assert!(matches!(
            parse("fail-boot").unwrap().command,
            Action::FailBoot
        ));
        assert!(matches!(
            parse("trial-deadline").unwrap().command,
            Action::TrialDeadline
        ));
        let cli = parse("--max-bytes 536870912 import /run/mica/import/update.micaupd").unwrap();
        assert_eq!(cli.max_bytes, Some(536_870_912));
        assert!(
            matches!(cli.command, Action::Import { archive } if archive == Path::new("/run/mica/import/update.micaupd"))
        );
        assert_eq!(parse("--max-bytes=7 probe").unwrap().max_bytes, Some(7));
        assert!(matches!(
            parse("reject abc").unwrap().command,
            Action::Reject { id } if id == "abc"
        ));
        assert!(matches!(
            parse("firmware-readback").unwrap().command,
            Action::FirmwareReadback { manifest, record: false }
                if manifest == Path::new("/mnt/data/meta/firmware.json")
        ));
        assert!(matches!(
            parse("firmware-readback /run/mica/firmware-receipt.json --record").unwrap().command,
            Action::FirmwareReadback { manifest, record: true }
                if manifest == Path::new("/run/mica/firmware-receipt.json")
        ));
        assert!(matches!(
            parse("--max-bytes 1 fetch --source=https://res.micaos.dev/update/").unwrap().command,
            Action::Fetch { source: Some(source) } if source == "https://res.micaos.dev/update/"
        ));
        assert!(matches!(
            parse("--max-bytes 1 set-fetch --kind core --source s --channel general --deployment d.json")
                .unwrap()
                .command,
            Action::SetFetch { kind: SetKind::Core, source: Some(source), channel: Some(channel), deployment: Some(d) }
                if source == "s" && channel == "general" && d == Path::new("d.json")
        ));
        assert!(matches!(
            parse("--max-bytes 1 set-check --channel general --kind core --source s")
                .unwrap()
                .command,
            Action::SetCheck {
                deployment: None,
                ..
            }
        ));
        assert!(matches!(
            parse("install /v/id.json --objects /v/objects --core-set /v/set.json").unwrap().command,
            Action::Install { descriptor, objects, core_set: Some(set), extensions, dropped }
                if descriptor == Path::new("/v/id.json")
                    && objects == Path::new("/v/objects")
                    && set == Path::new("/v/set.json")
                    && extensions.is_empty()
                    && dropped.is_empty()
        ));
        assert!(matches!(
            parse("install /v/id.json --objects /v/o --extension /v/a.json --drop-extension b --extension /v/c.json")
                .unwrap()
                .command,
            Action::Install { extensions, dropped, core_set: None, .. }
                if extensions == [Path::new("/v/a.json"), Path::new("/v/c.json")]
                    && dropped == ["b"]
        ));
        assert!(parse("install /v/id.json --objects /v/o --objects /v/p").is_err());
        assert!(matches!(
            parse("set-install /v/set.json --objects /v/o").unwrap().command,
            Action::SetInstall { set, objects }
                if set == Path::new("/v/set.json") && objects == Path::new("/v/o")
        ));
        assert!(matches!(
            parse("extension-install /v/ext.json --objects /v/o").unwrap().command,
            Action::ExtensionInstall { descriptor, objects }
                if descriptor == Path::new("/v/ext.json") && objects == Path::new("/v/o")
        ));
        assert!(matches!(
            parse("owner-cert-add /v/ca.pem --clock-synced --by console --source 192.0.2.1")
                .unwrap()
                .command,
            Action::OwnerCertAdd { certificate, clock_synced: true, by: factory_reset::Requester::Console, source }
                if certificate == Path::new("/v/ca.pem") && source == "192.0.2.1"
        ));
        assert!(matches!(
            parse("owner-cert-remove abc").unwrap().command,
            Action::OwnerCertRemove { sha256, by: factory_reset::Requester::Cli, source }
                if sha256 == "abc" && source == "mica-deploy owner-cert-remove"
        ));
        assert!(parse("owner-cert-add /v/ca.pem --by robot").is_err());
        assert!(matches!(
            parse("owner-certs").unwrap().command,
            Action::OwnerCerts
        ));
        assert!(matches!(
            parse("extension-remove rtl8125").unwrap().command,
            Action::ExtensionRemove { name, kernel: None } if name == "rtl8125"
        ));
        assert!(matches!(
            parse("extension-import /v/ext.micaupd").unwrap().command,
            Action::ExtensionImport { archive } if archive == Path::new("/v/ext.micaupd")
        ));
        assert!(matches!(
            parse("extension-drop rtl8125 --kernel k").unwrap().command,
            Action::ExtensionDrop { name, kernel } if name == "rtl8125" && kernel == "k"
        ));
        assert!(parse("extension-drop rtl8125").is_err());
        assert!(matches!(
            parse("extension-remove rtl8125 --kernel k").unwrap().command,
            Action::ExtensionRemove { name, kernel: Some(kernel) }
                if name == "rtl8125" && kernel == "k"
        ));
    }

    #[test]
    fn what_an_operator_types_parses() {
        for line in ["help", "-h", "--help"] {
            assert!(
                matches!(parse(line).unwrap().command, Action::Help),
                "{line}"
            );
        }
        for line in ["version", "-V", "--version"] {
            assert!(
                matches!(parse(line).unwrap().command, Action::Version),
                "{line}"
            );
        }
        assert_eq!(version_line(Some("0.0.4-1")), "mica-deploy 0.0.4");
        assert_eq!(version_line(Some("0.0.4")), "mica-deploy 0.0.4");
        assert_eq!(version_line(Some("")), "mica-deploy unknown");
        assert_eq!(version_line(None), "mica-deploy unknown");
        assert!(matches!(
            parse("update").unwrap().command,
            Action::Update {
                source: None,
                channel: None,
                archive: None,
                auto: false,
                reboot: false
            }
        ));
        assert!(matches!(
            parse("update --archive /media/u.micaupd --reboot").unwrap().command,
            Action::Update { archive: Some(a), source: None, auto: false, reboot: true, .. }
                if a == Path::new("/media/u.micaupd")
        ));
        assert!(matches!(
            parse("update --auto").unwrap().command,
            Action::Update {
                auto: true,
                reboot: false,
                archive: None,
                ..
            }
        ));
        assert!(matches!(
            parse("factory-reset").unwrap().command,
            Action::FactoryReset(ResetStep::Stage {
                reboot: false,
                by: factory_reset::Requester::Cli,
                ..
            })
        ));
        assert!(matches!(
            parse("factory-reset --reboot").unwrap().command,
            Action::FactoryReset(ResetStep::Stage { reboot: true, .. })
        ));
        assert!(matches!(
            parse("factory-reset --by console --source 10.0.0.2").unwrap().command,
            Action::FactoryReset(ResetStep::Stage {
                by: factory_reset::Requester::Console,
                source,
                ..
            }) if source == "10.0.0.2"
        ));
        assert!(matches!(
            parse("factory-reset --cancel").unwrap().command,
            Action::FactoryReset(ResetStep::Cancel)
        ));
        assert!(matches!(
            parse("factory-reset --finish").unwrap().command,
            Action::FactoryReset(ResetStep::Finish)
        ));
        let cli = parse("update --reboot --source https://u/ --channel lts --max-bytes 9").unwrap();
        assert_eq!(cli.max_bytes, Some(9));
        assert!(matches!(
            cli.command,
            Action::Update { source: Some(s), channel: Some(c), reboot: true, .. } if s == "https://u/" && c == "lts"
        ));
        assert!(matches!(
            parse("rollback").unwrap().command,
            Action::Rollback { reboot: false }
        ));
        assert!(matches!(
            parse("rollback --reboot").unwrap().command,
            Action::Rollback { reboot: true }
        ));
        // Source, channel and budget come from the device when not given.
        assert!(matches!(
            parse("check").unwrap().command,
            Action::Check { source: None }
        ));
        assert!(matches!(
            parse("set-check --kind core").unwrap().command,
            Action::SetCheck {
                source: None,
                channel: None,
                ..
            }
        ));
        assert_eq!(parse("probe").unwrap().max_bytes, None);
        assert_eq!(parse("probe --max-bytes=3").unwrap().max_bytes, Some(3));
    }

    #[test]
    fn a_malformed_command_line_is_refused() {
        for line in [
            "",
            "frobnicate",
            "status extra",
            "--max-bytes",
            "--max-bytes x probe",
            "--max-bytes 1 --max-bytes 2 probe",
            "--other 1 probe",
            "reject",
            "check --source",
            "check --source a --source b",
            "check --source a --channel b",
            "set-check --kind ui --source s --channel c",
            "set-check",
            "install /v/id.json",
            "firmware-readback --record=yes",
            "--max-bytes 1 probe --max-bytes 1",
            "update extra",
            "update --reboot=yes",
            "update --kind core",
            "rollback --source s",
            "update --archive",
            "update --archive a --source s",
            "update --archive a --channel c",
            "update --auto --reboot",
            "update --auto --archive a",
            "update --auto=yes",
            "factory-reset now",
            "factory-reset --by robot --source s",
            "factory-reset --cancel --finish",
            "factory-reset --cancel --reboot",
            "factory-reset --finish --by cli",
            "status --reboot",
            "extension-install /v/ext.json",
            "extension-remove",
            "extension-remove a b",
            "extension-remove a --kernel",
            "help me",
        ] {
            assert!(parse(line).is_err(), "{line:?} parsed");
        }
    }

    #[test]
    fn storage_requires_one_complete_physical_mount() {
        let mount = "35 22 253:2 / /mnt/system ro,noatime - ext4 /dev/vda2 ro\n";
        assert_eq!(
            mount_device(mount, "/mnt/system", "ext4", false).unwrap(),
            "253:2"
        );
        assert!(mount_device(mount, "/mnt/system", "ext4", true).is_err());
        assert!(mount_device(mount, "/mnt/system", "vfat", false).is_err());
        assert!(mount_device(&mount.repeat(2), "/mnt/system", "ext4", false).is_err());
        assert!(
            mount_device(
                &mount.replace(" / /mnt", " /roots /mnt"),
                "/mnt/system",
                "ext4",
                false
            )
            .is_err()
        );
    }

    #[test]
    fn a_ubifs_mount_is_bound_by_its_volume() {
        let mount = "36 22 0:21 / /mnt/data rw,noatime - ubifs ubi0:data rw\n";
        ubifs_mount(mount, "/mnt/data", "ubi0:data", true).unwrap();
        assert!(ubifs_mount(mount, "/mnt/data", "ubi1:data", true).is_err());
        assert!(ubifs_mount(mount, "/mnt/data", "ubi0:system", false).is_err());
        let ext4 = mount.replace("ubifs", "ext4");
        assert!(ubifs_mount(&ext4, "/mnt/data", "ubi0:data", true).is_err());
        let read_only = mount.replace(" rw,noatime ", " ro,noatime ");
        assert!(ubifs_mount(&read_only, "/mnt/data", "ubi0:data", true).is_err());
        ubifs_mount(&read_only, "/mnt/data", "ubi0:data", false).unwrap();
    }
}

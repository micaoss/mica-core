//! The `board` section of the signed boot policy: what a device reads instead
//! of its board's name, and every way a policy can be refused.
// Tests and fixtures answer a broken expectation by panicking.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/boards.rs"]
mod boards;

use mica_deploy::board::BoardFacts;
use serde_json::{Value, json};

/// A board's section as the cases carry it, to mutate.
fn section(board: &str) -> Value {
    serde_json::to_value(boards::policy(board)).unwrap()
}

/// What a device does with a section: its shape, then its rules.
fn read(section: &Value, arch: &str) -> anyhow::Result<BoardFacts> {
    let facts: BoardFacts = serde_json::from_value(section.clone())?;
    facts.validate(arch)?;
    Ok(facts)
}

#[test]
fn every_board_in_the_cases_reads_and_validates() {
    for board in boards::names() {
        read(&section(&board), &boards::arch(&board)).unwrap_or_else(|e| panic!("{board}: {e:#}"));
    }
}

/// The plan's refusals, each by name: an unknown backend or kernel format,
/// the backend disagreeing with the kernel or the firmware, records on the
/// wrong backend, impossible partition numbers, and firmware that leaves its
/// partition or reaches the records.
#[test]
fn an_inconsistent_board_section_is_refused_by_name() {
    let refusals: Vec<(&str, &str, Value, &str)> = vec![
        ("fit-rockchip", "/boot", json!("grub"), "unknown variant"),
        (
            "fit-rockchip",
            "/kernel",
            json!("zimage"),
            "unknown variant",
        ),
        (
            "fit-rockchip",
            "/kernel",
            json!("uki"),
            "boot backend and kernel format disagree",
        ),
        (
            "uefi-x64",
            "/kernel",
            json!("fit"),
            "boot backend and kernel format disagree",
        ),
        (
            "uefi-x64",
            "/firmware",
            json!({"format": "disk-range", "diskOffset": 32768, "maxBytes": 65536}),
            "firmware format disagrees with the boot backend",
        ),
        (
            "fit-rockchip",
            "/firmware",
            json!({"format": "efi", "partition": 1, "path": "EFI/BOOT/BOOTAA64.EFI"}),
            "firmware format disagrees with the boot backend",
        ),
        (
            "uefi-x64",
            "/records",
            json!({"startSector": 64, "sectors": 36800, "offsets": [16744448, 17793024], "size": 65536}),
            "a UEFI board carries no FIT boot records",
        ),
        (
            "fit-rockchip",
            "/partitions/data",
            json!(2),
            "invalid partition numbers",
        ),
        (
            "fit-rockchip",
            "/partitions/boot",
            json!(0),
            "invalid partition numbers",
        ),
        (
            "fit-rockchip",
            "/partitions/system",
            json!(129),
            "invalid partition numbers",
        ),
        (
            "uefi-x64",
            "/firmware",
            json!({"format": "efi", "partition": 2, "path": "EFI/BOOT/BOOTX64.EFI"}),
            "invalid EFI destination",
        ),
        (
            "uefi-x64",
            "/firmware",
            json!({"format": "efi", "partition": 1, "path": "EFI/../BOOTX64.EFI"}),
            "invalid EFI destination",
        ),
        (
            "uefi-x64",
            "/firmware",
            json!({"format": "efi", "partition": 1, "path": "boot/BOOTX64.EFI"}),
            "invalid EFI destination",
        ),
        // One byte into the first record copy.
        (
            "fit-rockchip",
            "/firmware",
            json!({"format": "disk-range", "diskOffset": 32768, "maxBytes": 16744449}),
            "invalid loader write range",
        ),
        // Inside the primary GPT.
        (
            "fit-rockchip",
            "/firmware",
            json!({"format": "disk-range", "diskOffset": 512, "maxBytes": 65536}),
            "invalid loader write range",
        ),
        // Past the end of the boot partition.
        (
            "fit-rockchip",
            "/firmware",
            json!({"format": "disk-range", "diskOffset": 18874368, "maxBytes": 65536}),
            "invalid loader write range",
        ),
        (
            "s905x5m",
            "/firmware",
            json!({"format": "emmc-boot", "area": "boot0", "payloadOffset": 512, "maxBytes": 0}),
            "invalid eMMC boot payload",
        ),
        (
            "s905x5m",
            "/firmware",
            json!({"format": "emmc-boot", "area": "boot2", "payloadOffset": 512, "maxBytes": 4193792}),
            "unknown variant",
        ),
        // A format name this device does not implement is refused, with no alias.
        (
            "fit-rockchip",
            "/firmware",
            json!({"format": "rockchip-loader", "diskOffset": 32768, "maxBytes": 16744448}),
            "unknown variant",
        ),
        (
            "fit-rockchip",
            "/records/size",
            json!(4096),
            "boot record size is not 65536",
        ),
    ];
    for (board, pointer, value, want) in refusals {
        let mut s = section(board);
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        let target = if parent.is_empty() {
            &mut s
        } else {
            s.pointer_mut(parent).unwrap()
        };
        target
            .as_object_mut()
            .unwrap()
            .insert(field.to_owned(), value);
        let error = format!("{:#}", read(&s, &boards::arch(board)).expect_err(pointer));
        assert!(
            error.contains(want),
            "{board} {pointer}: expected {want:?}, got {error:?}"
        );
    }
}

#[test]
fn fit_records_are_required_on_a_fit_board_and_unknown_keys_are_refused() {
    let mut s = section("fit-rockchip");
    s.as_object_mut().unwrap().remove("records");
    let error = format!("{:#}", read(&s, "arm64").expect_err("no records"));
    assert!(error.contains("FIT boot records absent"), "{error}");

    let mut s = section("uefi-x64");
    s["vendor"] = json!("x");
    assert!(read(&s, "amd64").is_err(), "an unknown key is refused");

    let mut s = section("uefi-x64");
    s.as_object_mut().unwrap().remove("partitions");
    assert!(read(&s, "amd64").is_err(), "partitions are required");
}

/// A board sized for a small part declares what it keeps free; a board that
/// declares nothing keeps 128 MiB on SYSTEM and DATA and 64 MiB on the ESP.
#[test]
fn the_reserves_are_the_policy_s_or_the_defaults() {
    const MIB: u64 = 1024 * 1024;
    let facts = read(&section("uefi-x64"), "amd64").unwrap();
    assert_eq!(
        (
            facts.reserves.system(),
            facts.reserves.esp(),
            facts.reserves.data()
        ),
        (128 * MIB, 64 * MIB, 128 * MIB)
    );
    assert!(
        !serde_json::to_value(&facts)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("reserves"),
        "an undeclared section is not written back"
    );

    let mut s = section("uefi-x64");
    s["reserves"] = json!({"system": 4 * MIB, "esp": 2 * MIB, "data": 8 * MIB});
    let facts = read(&s, "amd64").unwrap();
    assert_eq!(
        (
            facts.reserves.system(),
            facts.reserves.esp(),
            facts.reserves.data()
        ),
        (4 * MIB, 2 * MIB, 8 * MIB)
    );

    let mut s = section("fit-rockchip");
    s["reserves"] = json!({"data": 16 * MIB});
    let facts = read(&s, "arm64").unwrap();
    assert_eq!(
        (facts.reserves.system(), facts.reserves.data()),
        (128 * MIB, 16 * MIB)
    );

    let refusals = [
        (
            "fit-rockchip",
            json!({"esp": 2 * MIB}),
            "ESP reserve on a board with no ESP",
        ),
        (
            "uefi-x64",
            json!({"system": MIB - 1}),
            "invalid system reserve",
        ),
        (
            "uefi-x64",
            json!({"data": 1024 * MIB + 1}),
            "invalid data reserve",
        ),
        ("uefi-x64", json!({"esp": 0}), "invalid esp reserve"),
    ];
    for (board, reserves, want) in refusals {
        let mut s = section(board);
        s["reserves"] = reserves;
        let error = format!("{:#}", read(&s, &boards::arch(board)).expect_err(want));
        assert!(
            error.contains(want),
            "{board}: expected {want:?}, got {error:?}"
        );
    }
    let mut s = section("uefi-x64");
    s["reserves"] = json!({"swap": MIB});
    assert!(read(&s, "amd64").is_err(), "an unknown reserve is refused");
}

#[test]
fn an_architecture_the_device_does_not_run_is_refused() {
    let error = format!(
        "{:#}",
        read(&section("uefi-x64"), "riscv64").expect_err("riscv64")
    );
    assert!(error.contains("unsupported architecture"), "{error}");
}

/// A sysfs disk with the given partitions: `(name, number, start, size)`.
fn disk(parts: &[(&str, u32, u64, u64)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, number, start, size) in parts {
        let node = dir.path().join(name);
        std::fs::create_dir(&node).unwrap();
        std::fs::write(node.join("partition"), format!("{number}\n")).unwrap();
        std::fs::write(node.join("start"), format!("{start}\n")).unwrap();
        std::fs::write(node.join("size"), format!("{size}\n")).unwrap();
    }
    dir
}

/// The fail-closed guard: the boot partition is found by the number the
/// policy names and held to the geometry it names, before anything is
/// written. A later kernel whose policy disagrees with the disk refuses.
#[test]
fn the_boot_partition_is_held_to_the_signed_geometry() {
    use mica_deploy::deployments::boot_partition;
    let policy = boards::policy("fit-rockchip");
    let layout = policy.records.unwrap();
    let error = |parts: &[(&str, u32, u64, u64)], system: &str| {
        let dir = disk(parts);
        format!(
            "{:#}",
            boot_partition(&dir.path().join(system), &policy).expect_err(system)
        )
    };
    let firmware = ("zz-firmware", 1, layout.start_sector(), layout.sectors());
    let system = ("zz-system", 2, 36864, 4_194_304);
    let data = ("zz-data", 3, 4_231_168, 1_000_000);

    // The geometry matches: what stops this tree is only that its device
    // node is not a real block device.
    let e = error(&[firmware, system, data], "zz-system");
    assert!(
        !e.contains("geometry") && !e.contains("partition is absent"),
        "{e}"
    );

    let e = error(
        &[("zz-firmware", 1, 2048, layout.sectors()), system, data],
        "zz-system",
    );
    assert!(
        e.contains("FIRMWARE geometry differs from the signed boot policy"),
        "{e}"
    );
    let e = error(
        &[
            ("zz-firmware", 1, layout.start_sector(), 1024),
            system,
            data,
        ],
        "zz-system",
    );
    assert!(
        e.contains("FIRMWARE geometry differs from the signed boot policy"),
        "{e}"
    );

    // SYSTEM is not the partition the policy numbers.
    let e = error(&[firmware, ("zz-system", 3, 36864, 4_194_304)], "zz-system");
    assert!(e.contains("invalid SYSTEM partition"), "{e}");

    // No partition carries the boot number.
    let e = error(
        &[
            ("zz-firmware", 4, layout.start_sector(), layout.sectors()),
            system,
            data,
        ],
        "zz-system",
    );
    assert!(e.contains("boot partition is absent or ambiguous"), "{e}");
}

/// A board whose disk carries a partition of its own ahead of SYSTEM: the
/// numbers are the policy's, so nothing in the device assumes 1, 2 and 3.
#[test]
fn partition_numbers_come_from_the_policy() {
    use mica_deploy::deployments::boot_partition;
    let mut policy = boards::policy("fit-rockchip");
    policy.partitions = Some(mica_deploy::board::Partitions {
        boot: 1,
        system: 3,
        data: 4,
    });
    policy.validate("arm64").unwrap();
    let layout = policy.records.unwrap();
    let dir = disk(&[
        ("zz-firmware", 1, layout.start_sector(), layout.sectors()),
        ("zz-vendor", 2, 36864, 2048),
        ("zz-system", 3, 38912, 4_194_304),
        ("zz-data", 4, 4_233_216, 1_000_000),
    ]);
    let e = format!(
        "{:#}",
        boot_partition(&dir.path().join("zz-system"), &policy).expect_err("no device node")
    );
    assert!(
        !e.contains("SYSTEM") && !e.contains("geometry") && !e.contains("absent"),
        "{e}"
    );
}

/// The watchdog is the board's declaration: absent, `watchdog0` as always;
/// named, the one watchdog whose driver reports that identity, and a name that
/// matches none or several is refused rather than guessed.
#[test]
fn the_watchdog_is_the_one_the_policy_names() {
    use mica_deploy::boot::shutdown::resolve_watchdog;
    let class = tempfile::tempdir().unwrap();
    for (name, identity) in [
        ("watchdog0", "Software Watchdog"),
        ("watchdog1", "Synopsys DesignWare Watchdog"),
        ("watchdog2", "iTCO_wdt"),
        ("watchdog3", "iTCO_wdt"),
    ] {
        std::fs::create_dir(class.path().join(name)).unwrap();
        std::fs::write(
            class.path().join(name).join("identity"),
            format!("{identity}\n"),
        )
        .unwrap();
    }
    assert_eq!(resolve_watchdog(class.path(), None).unwrap(), "watchdog0");
    assert_eq!(
        resolve_watchdog(class.path(), Some("Synopsys DesignWare Watchdog")).unwrap(),
        "watchdog1"
    );
    for refused in ["iTCO_wdt", "absent", "Synopsys"] {
        let error = resolve_watchdog(class.path(), Some(refused))
            .expect_err(refused)
            .to_string();
        assert!(error.contains("absent or ambiguous"), "{refused}: {error}");
    }

    let mut s = section("fit-rockchip");
    s["watchdog"] = json!({"identity": "Synopsys DesignWare Watchdog"});
    let facts = read(&s, "arm64").unwrap();
    assert_eq!(
        facts.watchdog.and_then(|w| w.identity).as_deref(),
        Some("Synopsys DesignWare Watchdog")
    );
    for bad in [
        json!({"identity": ""}),
        json!({"identity": "x".repeat(33)}),
        json!({"identity": "a\nb"}),
    ] {
        let mut s = section("fit-rockchip");
        s["watchdog"] = bad;
        let error = format!("{:#}", read(&s, "arm64").expect_err("a bad identity"));
        assert!(error.contains("invalid watchdog identity"), "{error}");
    }
}

/// The handover window and the trial's confirm budget are the board's
/// declaration within their bounds, the defaults when it declares none, and
/// a value outside the bounds is refused.
#[test]
fn the_watchdog_windows_are_bounded_with_defaults() {
    let facts = read(&section("fit-rockchip"), "arm64").unwrap();
    assert_eq!(
        (facts.watchdog().handover_s(), facts.watchdog().confirm_s()),
        (120, 900)
    );
    let mut s = section("fit-rockchip");
    s["watchdog"] = json!({"handoverS": 30, "confirmS": 7200});
    let facts = read(&s, "arm64").unwrap();
    assert_eq!(facts.watchdog().identity, None);
    assert_eq!(
        (facts.watchdog().handover_s(), facts.watchdog().confirm_s()),
        (30, 7200)
    );
    s["watchdog"] = json!({"handoverS": 600, "confirmS": 120});
    assert!(read(&s, "arm64").is_ok());
    for (bad, field) in [
        (json!({"handoverS": 29}), "handoverS"),
        (json!({"handoverS": 601}), "handoverS"),
        (json!({"confirmS": 119}), "confirmS"),
        (json!({"confirmS": 7201}), "confirmS"),
    ] {
        let mut s = section("fit-rockchip");
        s["watchdog"] = bad;
        let error = format!("{:#}", read(&s, "arm64").expect_err(field));
        assert!(
            error.contains(&format!("invalid watchdog {field}")),
            "{error}"
        );
    }
    let mut s = section("fit-rockchip");
    s["watchdog"] = json!({"handoverSeconds": 120});
    assert!(read(&s, "arm64").is_err());
}

/// A loader a boot ROM reads from before the first partition is declared
/// like any other range: the device needs no code for where a ROM looks.
#[test]
fn a_loader_before_the_boot_partition_is_a_declaration() {
    let mut s = section("fit-rockchip");
    s["records"] = json!({"startSector": 2048, "sectors": 36800, "offsets": [16744448, 17793024], "size": 65536});
    s["firmware"] =
        json!({"format": "disk-range", "diskOffset": 32768, "maxBytes": 1048576 - 32768});
    read(&s, "arm64").unwrap();
}

/// DATA's project quotas are on unless the board turns them off, and only an
/// off switch is written back.
#[test]
fn data_quotas_are_on_unless_the_board_turns_them_off() {
    let facts = read(&section("uefi-x64"), "amd64").unwrap();
    assert!(facts.data_quotas);
    assert!(
        !serde_json::to_value(&facts)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("dataQuotas")
    );

    let mut s = section("fit-rockchip");
    s["dataQuotas"] = json!(false);
    let facts = read(&s, "arm64").unwrap();
    assert!(!facts.data_quotas);
    assert_eq!(
        serde_json::to_value(&facts).unwrap()["dataQuotas"],
        json!(false)
    );

    s["dataQuotas"] = json!("no");
    assert!(read(&s, "arm64").is_err(), "the switch is a boolean");
}

/// A FIT board's loader verifies the FIT's signature unless the board says it
/// only checks hashes; only `none` is written back, and only a FIT board may
/// say it.
#[test]
fn boot_trust_is_fit_unless_a_fit_board_says_none() {
    use mica_deploy::board::BootTrust;
    let facts = read(&section("fit-rockchip"), "arm64").unwrap();
    assert_eq!(facts.boot_trust, BootTrust::Fit);
    assert!(
        !serde_json::to_value(&facts)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("bootTrust")
    );

    let mut s = section("fit-rockchip");
    s["bootTrust"] = json!("none");
    let facts = read(&s, "arm64").unwrap();
    assert_eq!(facts.boot_trust, BootTrust::None);
    assert_eq!(
        serde_json::to_value(&facts).unwrap()["bootTrust"],
        json!("none")
    );
    s["bootTrust"] = json!("fit");
    assert_eq!(read(&s, "arm64").unwrap().boot_trust, BootTrust::Fit);
    s["bootTrust"] = json!("hashes");
    assert!(read(&s, "arm64").is_err(), "an unknown trust is refused");

    let mut s = section("uefi-x64");
    s["bootTrust"] = json!("none");
    let error = format!("{:#}", read(&s, "amd64").expect_err("UEFI with trust none"));
    assert!(
        error.contains("boot trust none on a board without FIT"),
        "{error}"
    );
}

/// A UBI board: FIT, its UBI device, no quotas, a loader in an MTD partition
/// of its own, and nothing of a GPT disk. Each refusal by name.
#[test]
fn a_ubi_board_section_is_refused_by_name() {
    use mica_deploy::board::Storage;
    let facts = read(&section("qemu-armhf"), "armhf").unwrap();
    assert_eq!(facts.storage, Storage::Ubi);
    assert_eq!(facts.ubi.unwrap().mtd, "ubi");
    assert!(facts.partitions.is_none());
    let error = format!(
        "{:#}",
        read(&section("qemu-armhf"), "armhf")
            .unwrap()
            .gpt_partitions()
            .unwrap_err()
    );
    assert!(error.contains("UBI"), "{error}");

    let refusals: Vec<(&str, Value, &str)> = vec![
        (
            "/boot",
            json!("uefi"),
            "boot backend and kernel format disagree",
        ),
        ("/ubi/mtd", json!(""), "invalid UBI MTD partition"),
        ("/ubi/mtd", json!("ubi root"), "invalid UBI MTD partition"),
        // Below the system reserve it must hold, and above 4 GiB.
        (
            "/ubi/storeReserve",
            json!(1024 * 1024),
            "invalid UBI store reserve",
        ),
        (
            "/ubi/storeReserve",
            json!(4096_u64 * 1024 * 1024 + 1),
            "invalid UBI store reserve",
        ),
        ("/dataQuotas", json!(true), "UBIFS has no project quotas"),
        (
            "/firmware",
            json!({"format": "disk-range", "diskOffset": 32768, "maxBytes": 1048576}),
            "firmware format disagrees with the boot backend",
        ),
        (
            "/firmware",
            json!({"format": "mtd-loader", "partition": "ubi", "maxBytes": 1048576}),
            "the loader shares the UBI partition",
        ),
        (
            "/firmware",
            json!({"format": "mtd-loader", "partition": "u-boot", "maxBytes": 0}),
            "invalid MTD loader",
        ),
        (
            "/partitions",
            json!({"boot": 1, "system": 2, "data": 3}),
            "a UBI board carries no GPT partitions or record geometry",
        ),
        (
            "/records",
            section("fit-rockchip")["records"].clone(),
            "a UBI board carries no GPT partitions or record geometry",
        ),
        (
            "/reserves",
            json!({"esp": 4 * 1024 * 1024}),
            "an ESP reserve on a board with no ESP",
        ),
    ];
    for (pointer, value, refusal) in refusals {
        let mut s = section("qemu-armhf");
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        s.pointer_mut(if parent.is_empty() { "" } else { parent })
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(key.to_owned(), value);
        let error = format!("{:#}", read(&s, "armhf").expect_err(pointer));
        assert!(
            error.contains(refusal),
            "{pointer}: {error} does not name {refusal}"
        );
    }

    let mut s = section("qemu-armhf");
    s.as_object_mut().unwrap().remove("ubi");
    let error = format!("{:#}", read(&s, "armhf").expect_err("no ubi"));
    assert!(error.contains("UBI device absent"), "{error}");
    s = section("qemu-armhf");
    s.as_object_mut().unwrap().remove("storage");
    let error = format!("{:#}", read(&s, "armhf").expect_err("gpt"));
    assert!(
        error.contains("a GPT board carries no UBI device"),
        "{error}"
    );
    s["storage"] = json!("nand");
    assert!(read(&s, "armhf").is_err(), "an unknown storage is refused");
    let mut s = section("fit-rockchip");
    s.as_object_mut().unwrap().remove("partitions");
    let error = format!("{:#}", read(&s, "arm64").expect_err("no partitions"));
    assert!(error.contains("GPT partitions absent"), "{error}");
}

/// A `gpt` board's DATA is formatted as the image's DATA was made: the core's
/// default is the assembly's (mica-build `roles/ext4-common.ts`), which every
/// `gpt` case states, and secure erase is off unless the board turns it on.
#[test]
fn data_format_defaults_to_how_the_image_makes_data() {
    use mica_deploy::board::DataFormat;
    for (board, arch) in [
        ("uefi-x64", "amd64"),
        ("uefi-arm64", "arm64"),
        ("fit-rockchip", "arm64"),
        ("s905x5m", "arm64"),
    ] {
        let facts = read(&section(board), arch).unwrap();
        assert_eq!(
            facts.data_format,
            Some(DataFormat::default_for(true)),
            "{board}"
        );
    }
    let mut s = section("fit-rockchip");
    s.as_object_mut().unwrap().remove("dataFormat");
    let fit_rockchip = read(&s, "arm64").unwrap();
    assert!(fit_rockchip.data_format.is_none());
    assert_eq!(fit_rockchip.data_format(), DataFormat::default_for(true));
    assert!(!fit_rockchip.data_format().secure_erase);

    s["dataQuotas"] = json!(false);
    let plain = read(&s, "arm64").unwrap().data_format();
    assert_eq!(plain, DataFormat::default_for(false));
    assert_eq!(plain.features, "^orphan_file,^metadata_csum_seed");
    assert_eq!(plain.bytes_per_inode, None);

    let mut s = section("uefi-x64");
    s["dataFormat"]["secureErase"] = json!(true);
    let facts = read(&s, "amd64").unwrap();
    assert!(facts.data_format().secure_erase);
    assert_eq!(
        serde_json::to_value(&facts).unwrap(),
        s,
        "only true is written"
    );
}

#[test]
fn a_bad_data_format_is_refused_by_name() {
    let refusals: Vec<(&str, Value, &str)> = vec![
        (
            "/dataFormat/features",
            json!(""),
            "invalid DATA format features",
        ),
        (
            "/dataFormat/features",
            json!("project,,quota"),
            "invalid DATA format features",
        ),
        (
            "/dataFormat/features",
            json!("project quota"),
            "invalid DATA format features",
        ),
        (
            "/dataFormat/features",
            json!("-q,project"),
            "invalid DATA format features",
        ),
        (
            "/dataFormat/features",
            json!("^orphan_file"),
            "DATA quotas without the project and quota features",
        ),
        (
            "/dataFormat/bytesPerInode",
            json!(1024),
            "invalid DATA bytes per inode",
        ),
        (
            "/dataFormat/bytesPerInode",
            json!(20000),
            "invalid DATA bytes per inode",
        ),
        (
            "/dataFormat/bytesPerInode",
            json!(2_097_152),
            "invalid DATA bytes per inode",
        ),
        ("/dataFormat/inodes", json!(1), "unknown field"),
        ("/dataFormat/secureErase", json!("yes"), "invalid type"),
    ];
    for (pointer, value, expected) in refusals {
        let mut s = section("uefi-x64");
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        s.pointer_mut(parent).unwrap()[field] = value.clone();
        let error = format!("{:#}", read(&s, "amd64").unwrap_err());
        assert!(error.contains(expected), "{pointer} = {value}: {error}");
    }

    let mut s = section("qemu-armhf");
    s["dataFormat"] = json!({"features": "^orphan_file"});
    let error = format!("{:#}", read(&s, "armhf").unwrap_err());
    assert!(error.contains("not formatted with mke2fs"), "{error}");
}

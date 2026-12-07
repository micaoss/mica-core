use std::sync::Arc;

use super::*;
use crate::openrc::FakeCommands;

fn units(fake: &Arc<FakeCommands>) -> OpenrcUnits {
    OpenrcUnits::new(Arc::clone(fake) as Arc<dyn Commands>)
}

#[test]
fn a_service_unit_maps_onto_its_script_and_a_template_onto_a_multiplexed_one() {
    assert_eq!(service_name("mica-sshd.service").unwrap(), "mica-sshd");
    assert_eq!(
        service_name("hostapd@wlan0.service").unwrap(),
        "hostapd.wlan0"
    );
    assert!(service_name("mica.timer").is_err());
    assert!(service_name(".service").is_err());
    assert!(service_name("a b.service").is_err());
}

#[tokio::test]
async fn states_are_systemd_s_words_for_openrc_s_exit_codes() {
    let fake = Arc::new(FakeCommands::default());
    fake.answer("rc-service mica-sshd status", 0, "");
    fake.answer("rc-service mica-mqttd status", 32, "");
    fake.answer("rc-service mica-mqtt-broker status", 3, "");
    let units = units(&fake);
    assert_eq!(
        units.active_state("mica-sshd.service").await.unwrap(),
        "active"
    );
    assert_eq!(
        units.active_state("mica-mqttd.service").await.unwrap(),
        "failed"
    );
    assert_eq!(
        units
            .active_state("mica-mqtt-broker.service")
            .await
            .unwrap(),
        "inactive"
    );
    assert_eq!(
        units.unit_file_state("mica-sshd.service").await.unwrap(),
        "static"
    );
}

#[tokio::test]
async fn verbs_run_rc_service_and_enablement_runs_nothing() {
    let fake = Arc::new(FakeCommands::default());
    let units = units(&fake);
    units.start("mica-sshd.service").await.unwrap();
    units.restart("mica-sshd.service").await.unwrap();
    units.stop("mica-sshd.service").await.unwrap();
    units.enable("mica-sshd.service").await.unwrap();
    units.disable("mica-sshd.service").await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "rc-service mica-sshd start",
            "rc-service mica-sshd restart",
            "rc-service mica-sshd stop"
        ]
    );
}

#[tokio::test]
async fn a_refused_verb_is_an_error() {
    let fake = Arc::new(FakeCommands::default());
    fake.answer("rc-service mica-sshd start", 1, "");
    assert!(units(&fake).start("mica-sshd.service").await.is_err());
}

#[tokio::test]
async fn only_a_crashed_service_is_zapped() {
    let fake = Arc::new(FakeCommands::default());
    fake.answer("rc-service mica-sshd status", 32, "");
    fake.answer("rc-service mica-mqttd status", 0, "");
    let units = units(&fake);
    units.reset_failed("mica-sshd.service").await.unwrap();
    units.reset_failed("mica-mqttd.service").await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "rc-service mica-sshd status",
            "rc-service mica-sshd zap",
            "rc-service mica-mqttd status"
        ]
    );
}

fn waiting(fake: &Arc<FakeCommands>, svcdir: &std::path::Path, wait_ms: u64) -> OpenrcUnits {
    units(fake).with_runlevel(
        svcdir,
        std::time::Duration::from_millis(wait_ms),
        std::time::Duration::from_millis(10),
    )
}

/// While OpenRC starts a runlevel, a start waits for it and runs after; the
/// same for a runlevel being stopped.
#[tokio::test]
async fn a_verb_waits_while_openrc_starts_or_stops_a_runlevel() {
    for marker in ["rc.starting", "rc.stopping"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(marker)).unwrap();
        let fake = Arc::new(FakeCommands::default());
        let units = waiting(&fake, dir.path(), 5000);
        let start = tokio::spawn(async move { units.start("mica-ntpd.service").await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            fake.calls().is_empty(),
            "{marker}: rc-service ran while the runlevel was changing"
        );
        std::fs::remove_dir(dir.path().join(marker)).unwrap();
        start.await.unwrap().unwrap();
        assert_eq!(fake.calls(), ["rc-service mica-ntpd start"], "{marker}");
    }
}

/// Stop, restart and zap wait as start does; a runlevel that does not
/// finish within the bound is waited for no longer, and each verb goes ahead.
/// So with the wait no start of micad's overlaps a runlevel member's start of
/// the same service: mica-sshd (mica-sshd-boot), mica-containerd and the
/// user's units (mica-units, mica-local) are all started from members.
#[tokio::test]
async fn every_lock_taking_verb_waits_and_goes_ahead_after_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("rc.starting")).unwrap();
    let fake = Arc::new(FakeCommands::default());
    fake.answer("rc-service mica-sshd status", 32, "");
    let units = waiting(&fake, dir.path(), 100);
    let started = std::time::Instant::now();
    units.start("mica-sshd.service").await.unwrap();
    units.stop("mica-sshd.service").await.unwrap();
    units.restart("mica-sshd.service").await.unwrap();
    units.reset_failed("mica-sshd.service").await.unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(400),
        "four verbs, each waited out its bound: {:?}",
        started.elapsed()
    );
    assert_eq!(
        fake.calls(),
        [
            "rc-service mica-sshd start",
            "rc-service mica-sshd stop",
            "rc-service mica-sshd restart",
            "rc-service mica-sshd status",
            "rc-service mica-sshd zap"
        ]
    );
}

/// A status takes no lock and never waits.
#[tokio::test]
async fn a_status_does_not_wait_for_the_runlevel() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("rc.starting")).unwrap();
    let fake = Arc::new(FakeCommands::default());
    fake.answer("rc-service mica-ntpd status", 3, "");
    let units = waiting(&fake, dir.path(), 60_000);
    assert_eq!(
        units.active_state("mica-ntpd.service").await.unwrap(),
        "inactive"
    );
}

/// The host's commands, saying on the console when each one runs and whether
/// OpenRC was still starting a runlevel then.
struct Announced;

#[async_trait::async_trait]
impl Commands for Announced {
    async fn run(&self, program: &str, args: &[&str]) -> anyhow::Result<super::super::Output> {
        let uptime = std::fs::read_to_string("/proc/uptime").unwrap_or_default();
        println!(
            "VM probe runs {program} {} at {} with rc.starting {}",
            args.join(" "),
            uptime.split('.').next().unwrap_or("?"),
            if std::path::Path::new("/run/openrc/rc.starting").exists() {
                "present"
            } else {
                "gone"
            }
        );
        super::super::Host.run(program, args).await
    }
}

/// The OpenRC VM cases `runlevel` and `runlevel-nowait`
/// (scripts/vm/deadline.sh), run by a default-runlevel member while the
/// runlevel is held open: micad's start of a later member of that runlevel.
/// With MICA_VM_NO_WAIT set the start does not wait, as before this wait.
#[tokio::test]
#[ignore = "runs in the OpenRC VM guest"]
async fn vm_a_start_during_the_runlevel() {
    let units = OpenrcUnits::new(Arc::new(Announced));
    let units = if std::env::var_os("MICA_VM_NO_WAIT").is_some() {
        units.with_runlevel(
            std::path::Path::new("/nonexistent"),
            RUNLEVEL_WAIT,
            RUNLEVEL_POLL,
        )
    } else {
        units
    };
    match units.start("vm-ntpd.service").await {
        Ok(()) => println!("VM probe start ok"),
        Err(error) => println!("VM probe start failed: {error:#}"),
    }
}

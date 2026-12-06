//! Bench acceptance for the periodic runner over SocketCAN.
#![cfg(all(target_os = "linux", feature = "socketcan"))]

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use fieldbus_core::j1939::{
    crc8_j1850, sensor_frame, Id, Payload, PGN_COMMAND, SA_CONTROLLER, STATUS_OK, STATUS_SAFE,
};
use fieldbus_core::SafeReason;
use fieldbus_host::bus::CanBus;
use fieldbus_host::runner::{self, Mode, RunConfig, ThreadPolicy};
use fieldbus_host::socketcan::SocketCanBus;

const PERIOD_US: u64 = 10_000;
const WATCHDOG_US: u64 = 80_000;

fn interface_kind(interface: &str) -> String {
    let output = Command::new("ip")
        .args(["-j", "-details", "link", "show", "dev", interface])
        .output()
        .expect("run iproute2");
    assert!(output.status.success(), "cannot inspect {interface}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("ip JSON");
    json[0]["linkinfo"]["info_kind"]
        .as_str()
        .expect("CAN interface kind")
        .to_string()
}

fn commands(peer: &mut SocketCanBus) -> Vec<Payload> {
    peer.recv_until(0)
        .into_iter()
        .filter(|frame| {
            let id = Id::unpack(frame.id);
            id.pgn() == PGN_COMMAND && id.source_address == SA_CONTROLLER
        })
        .map(|frame| {
            assert_eq!(frame.dlc, 8);
            assert_eq!(frame.data[7], crc8_j1850(&frame.data[..7]));
            Payload::decode(&frame.data)
        })
        .collect()
}

#[test]
#[ignore = "set FIELDBUS_BENCH_MODE, FIELDBUS_NODE_IFACE and FIELDBUS_PEER_IFACE"]
fn observes_safe_command_after_sensor_loss() {
    let mode = std::env::var("FIELDBUS_BENCH_MODE").expect("explicit bench mode");
    let node_iface = std::env::var("FIELDBUS_NODE_IFACE").expect("controller interface");
    let peer_iface = std::env::var("FIELDBUS_PEER_IFACE").expect("sensor and observer interface");
    match mode.as_str() {
        "virtual" => {
            assert_eq!(node_iface, peer_iface);
            assert_eq!(interface_kind(&node_iface), "vcan");
        }
        "physical" => {
            assert_ne!(node_iface, peer_iface, "use two independent CAN adapters");
            for interface in [&node_iface, &peer_iface] {
                assert_eq!(interface_kind(interface), "can");
                assert!(
                    std::path::Path::new("/sys/class/net")
                        .join(interface)
                        .join("device")
                        .exists(),
                    "{interface} has no backing device"
                );
            }
        }
        _ => panic!("bench mode must be virtual or physical"),
    }

    let mut peer = SocketCanBus::open(&peer_iface, Duration::ZERO).expect("open peer");
    let mut controller = SocketCanBus::open(&node_iface, Duration::ZERO).expect("open controller");
    let task = thread::spawn(move || {
        runner::run(
            &mut controller,
            RunConfig {
                cycles: 45,
                period_us: PERIOD_US,
                control_thread_policy: ThreadPolicy::DefaultTimeshare,
                watchdog_timeout_us: WATCHDOG_US,
                mode: Mode::RealTime,
            },
            None,
        )
    });

    let mut saw_active = false;
    let mut sensor_stop = Instant::now();
    for sequence in 0..12 {
        let value = if sequence % 2 == 0 { 500 } else { 700 };
        sensor_stop = Instant::now();
        peer.send(sensor_frame(sequence, value, STATUS_OK))
            .expect("send sensor frame");
        thread::sleep(Duration::from_micros(PERIOD_US));
        saw_active |= commands(&mut peer)
            .iter()
            .any(|command| command.status == STATUS_OK && command.value != 0);
    }
    assert!(saw_active, "peer never observed an active controller");
    let safe_received = loop {
        if commands(&mut peer)
            .iter()
            .any(|command| command.status == STATUS_SAFE && command.value == 0)
        {
            break sensor_stop.elapsed();
        }
        assert!(
            sensor_stop.elapsed() < Duration::from_millis(150),
            "safe command timed out"
        );
        thread::sleep(Duration::from_millis(1));
    };

    peer.send(sensor_frame(12, 500, STATUS_OK))
        .expect("resume sensor input after safe command");
    let outcome = task.join().expect("join controller");
    let after_resume = commands(&mut peer);
    assert_eq!(outcome.accepted, 13, "all frames, including resumed input");
    assert_eq!(outcome.rejected, 0);
    let safe_state = outcome.safe_state.expect("watchdog latched");
    assert!(matches!(
        safe_state.reason,
        SafeReason::SensorStale {
            timeout_us: WATCHDOG_US,
            ..
        }
    ));
    assert!(safe_state.time_since_last_accepted_us() >= WATCHDOG_US);
    assert!(outcome.actuator_zero_since_trip);
    assert!(!after_resume.is_empty());
    assert!(after_resume
        .iter()
        .all(|command| command.status == STATUS_SAFE && command.value == 0));
    println!(
        "mode={mode} accepted={} rejected={} safe_command_ms={:.3} p99_wake_us={} missed_periods={}",
        outcome.accepted, outcome.rejected, safe_received.as_secs_f64() * 1000.0,
        outcome.jitter.p99_us(), outcome.misses.len()
    );
}

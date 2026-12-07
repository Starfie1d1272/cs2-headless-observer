use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use cs2_headless_observer::native::abi::NativeStartError;
use cs2_headless_observer::native::password::SecretBytes;
use cs2_headless_observer::native::{ObserverPort, ReceivedPacket};
use cs2_headless_observer::session::driver::{
    DriverEmit, DriverPhase, ObserverDriver, RecoveryState,
};
use cs2_headless_observer::session::reporting::{FaultSummary, HealthV3, ReportV3, SyncJsonlSink};
use cs2_headless_observer::session::supervisor::{
    classify_session_error, decide_recovery, finalize_managed_exit, read_managed_config,
    run_single_attempt, session_error_reason, spawn_stop_watcher, AttemptCategory, AttemptExit,
    RecoveryAction,
};
use cs2_headless_observer::session::SessionError;
use cs2_headless_observer::wire::bits::{encode_pb_bytes, encode_pb_varint, encode_varint};
use cs2_headless_observer::wire::channel::{
    decode_frame, decode_messages, encode_message, join_messages, reliable_frame,
};
use cs2_headless_observer::wire::proto::CNetMsgTick;
use prost::Message;

struct MockPort {
    pub state: i32,
    pub failure: i32,
    pub remote_end_reason: i32,
    pub remote_id: u64,
    pub local_id: u64,
    pub auth2_accepted: bool,
    pub ticket_requested: bool,
    pub auth_bytes: Vec<u8>,
    pub sent: Vec<(Vec<u8>, i32)>,
    pub inbound: VecDeque<ReceivedPacket>,
}

impl MockPort {
    fn new() -> Self {
        let mut auth = Vec::new();
        auth.extend_from_slice(&76561198000000123u64.to_le_bytes());
        auth.extend_from_slice(b"MOCK_TICKET_BYTES");
        Self {
            state: 3,
            failure: 7,
            remote_end_reason: 0,
            remote_id: 90071996842377217,
            local_id: 76561198000000123,
            auth2_accepted: false,
            ticket_requested: false,
            auth_bytes: auth,
            sent: Vec::new(),
            inbound: VecDeque::new(),
        }
    }

    fn push_packet(&mut self, data: Vec<u8>, reliable: bool) {
        self.inbound.push_back(ReceivedPacket {
            data,
            reliable,
            dequeue_ns: 1000,
            sdk_queue_age_us: Some(500),
        });
    }
}

impl ObserverPort for MockPort {
    fn state(&self) -> i32 {
        self.state
    }
    fn failure(&self) -> i32 {
        self.failure
    }
    fn remote_end_reason(&self) -> i32 {
        self.remote_end_reason
    }
    fn pump(&mut self, _now_ms: u64) {}
    fn remote_id(&self) -> u64 {
        self.remote_id
    }
    fn local_id(&self) -> u64 {
        self.local_id
    }
    fn accept_server_auth2(&mut self) -> Result<(), String> {
        self.auth2_accepted = true;
        self.state = 7;
        Ok(())
    }
    fn request_ticket(&mut self) -> Result<(), String> {
        self.ticket_requested = true;
        self.state = 4;
        Ok(())
    }
    fn with_auth<F, R>(&self, f: F) -> Result<R, String>
    where
        F: FnOnce(&[u8]) -> Result<R, String>,
    {
        f(&self.auth_bytes)
    }
    fn send(&mut self, data: &[u8], flags: i32) -> Result<(), String> {
        self.sent.push((data.to_vec(), flags));
        Ok(())
    }
    fn receive(&mut self) -> Result<Option<ReceivedPacket>, String> {
        Ok(self.inbound.pop_front())
    }
    fn close(&mut self) {
        self.state = 6;
    }
}

fn make_challenge(auth_proto: u32, challenge_num: u32, peer: u64, context: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\xff\xff\xff\xffA");
    out.extend_from_slice(&challenge_num.to_le_bytes());
    out.extend_from_slice(&auth_proto.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&peer.to_le_bytes());
    out.push(1);
    out.extend_from_slice(context);
    out.push(0);
    out
}

fn make_connection_inner() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\xff\xff\xff\xffB");
    encode_varint(0, &mut out);
    while out.len() < 16 {
        out.push(b'0');
    }
    out
}

fn pack_bits(bits: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; bits.len().div_ceil(8)];
    for (i, &b) in bits.iter().enumerate() {
        if b != 0 {
            out[i / 8] |= 1 << (i & 7);
        }
    }
    out
}

fn push_bits(vec: &mut Vec<u8>, val: u64, count: u8) {
    for i in 0..count {
        vec.push(((val >> i) & 1) as u8);
    }
}

fn build_world_init_messages(steam: u64) -> (Vec<(u32, Vec<u8>)>, Vec<u8>) {
    // 40: ServerInfo
    let mut srv = Vec::new();
    encode_pb_varint(1, 14191, &mut srv);
    encode_pb_varint(2, 7, &mut srv);
    encode_pb_varint(11, 1, &mut srv);
    srv.push(0x6d);
    srv.extend_from_slice(&(1.0f32 / 64.0f32).to_le_bytes());
    encode_pb_bytes(15, b"de_test", &mut srv);

    // 41: FlattenedSerializer
    let mut ser_msg = Vec::new();
    let mut s = Vec::new();
    encode_pb_varint(1, 0, &mut s);
    encode_pb_varint(2, 0, &mut s);
    encode_pb_varint(3, 0, &mut s);
    encode_pb_bytes(1, &s, &mut ser_msg);
    for sym in ["CCSPlayerController", "m_steamID", "uint64", "fixed64"] {
        encode_pb_bytes(2, sym.as_bytes(), &mut ser_msg);
    }
    let mut fld = Vec::new();
    encode_pb_varint(1, 2, &mut fld);
    encode_pb_varint(2, 1, &mut fld);
    encode_pb_varint(10, 3, &mut fld);
    encode_pb_bytes(3, &fld, &mut ser_msg);

    // 42: ClassInfo
    let mut cls = Vec::new();
    let mut c0 = Vec::new();
    encode_pb_varint(1, 0, &mut c0);
    encode_pb_bytes(3, b"CCSPlayerController", &mut c0);
    encode_pb_bytes(2, &c0, &mut cls);

    // field_wire for m_steamID
    let mut fw = vec![0u8, 1, 0];
    push_bits(&mut fw, steam, 64);
    let fw_bytes = pack_bits(&fw);

    // 44: instancebaseline
    let mut st_bits = vec![1u8, 1, 0];
    push_bits(&mut st_bits, 48, 8);
    push_bits(&mut st_bits, 0, 8);
    st_bits.push(1);
    push_bits(&mut st_bits, fw_bytes.len() as u64, 17);
    for &b in &fw_bytes {
        push_bits(&mut st_bits, b as u64, 8);
    }
    let mut st_ib = Vec::new();
    encode_pb_bytes(1, b"instancebaseline", &mut st_ib);
    encode_pb_varint(2, 1, &mut st_ib);
    encode_pb_bytes(7, &pack_bits(&st_bits), &mut st_ib);

    // 44: userinfo
    let mut uinfo_val = vec![0x11u8];
    uinfo_val.extend_from_slice(&steam.to_le_bytes());
    encode_pb_varint(3, 42, &mut uinfo_val);
    let mut ui_bits = vec![1u8, 1, 0];
    push_bits(&mut ui_bits, 48, 8);
    push_bits(&mut ui_bits, 0, 8);
    ui_bits.push(1);
    push_bits(&mut ui_bits, uinfo_val.len() as u64, 17);
    for &b in &uinfo_val {
        push_bits(&mut ui_bits, b as u64, 8);
    }
    let mut st_ui = Vec::new();
    encode_pb_bytes(1, b"userinfo", &mut st_ui);
    encode_pb_varint(2, 1, &mut st_ui);
    encode_pb_bytes(7, &pack_bits(&ui_bits), &mut st_ui);

    (
        vec![
            (40, srv),
            (41, ser_msg),
            (42, cls),
            (44, st_ib),
            (44, st_ui),
        ],
        fw,
    )
}

fn make_full_snapshot(tick: u32, fw: &[u8]) -> Vec<u8> {
    let mut pe_bits = Vec::new();
    push_bits(&mut pe_bits, 1, 6);
    push_bits(&mut pe_bits, 2, 2);
    pe_bits.push(0);
    push_bits(&mut pe_bits, 1, 17);
    push_bits(&mut pe_bits, 0, 8);
    pe_bits.extend_from_slice(fw);
    let mut pe = Vec::new();
    encode_pb_varint(2, 1, &mut pe);
    encode_pb_varint(10, 0, &mut pe);
    encode_pb_varint(12, tick as u64, &mut pe);
    encode_pb_bytes(7, &pack_bits(&pe_bits), &mut pe);
    encode_pb_bytes(19, &[], &mut pe);
    pe
}

fn make_signon(state: u64, spawn_count: u64) -> Vec<u8> {
    let mut sig = Vec::new();
    encode_pb_varint(1, state, &mut sig);
    encode_pb_varint(2, spawn_count, &mut sig);
    sig
}

fn pack_reliable_msgs(msgs: &[(u32, Vec<u8>)], tick_hint: u32) -> Vec<u8> {
    let encoded: Vec<(Vec<u8>, usize)> = msgs
        .iter()
        .map(|(id, body)| encode_message(*id, body).unwrap())
        .collect();
    let (joined, _) = join_messages(&encoded).unwrap();
    reliable_frame(&joined, tick_hint).unwrap()
}

#[test]
fn test_full_end_to_end_lifecycle_world_reset_recovery_and_1038_drain() {
    let steam: u64 = 76561198000000123;
    let port = MockPort::new();
    let mut driver =
        ObserverDriver::new(port, 14191, SecretBytes::new(b"pw123".to_vec()), 1, 0).unwrap();

    // 1. Auth3 handshake -> ticket -> connect -> channel
    driver.step(10).unwrap();
    let ch = make_challenge(3, 0xAABBCCDD, 90071996842377217, b"connect0x00000000");
    driver.port.push_packet(ch, false);
    driver.step(20).unwrap();
    assert!(driver.port.ticket_requested);
    driver.port.state = 5;
    driver.step(30).unwrap();
    driver.port.push_packet(make_connection_inner(), false);
    driver.step(40).unwrap();
    assert_eq!(driver.phase, DriverPhase::Channel);

    // 2. Signon 3 (NEW) -> 4 (PRESPAWN) -> 5 (SPAWN) -> FULL Snapshot (natural full_sent!)
    let (init_msgs, fw) = build_world_init_messages(steam);
    let mut batch1 = init_msgs.clone();
    batch1.push((7, make_signon(3, 7)));
    driver
        .port
        .push_packet(pack_reliable_msgs(&batch1, 10), true);
    driver.step(50).unwrap();
    assert!(driver.world_sync.new_sent);

    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(4, 7))], 20), true);
    driver.step(60).unwrap();
    assert!(driver.world_sync.prespawn_sent);

    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(5, 7))], 30), true);
    driver.step(70).unwrap();
    assert!(driver.world_sync.spawn_sent);
    assert!(!driver.world_sync.full_sent);

    // Send Tick(100) + FULL PacketEntities(100)
    let mut tick_pb = Vec::new();
    encode_pb_varint(1, 100, &mut tick_pb);
    driver.port.push_packet(
        pack_reliable_msgs(&[(4, tick_pb), (55, make_full_snapshot(100, &fw))], 100),
        true,
    );
    driver.step(200).unwrap();
    // full_sent becomes true naturally without manual mutation!
    assert!(driver.world_sync.full_sent);
    assert!(driver.ever_full);
    assert_eq!(driver.core.entities.get(1).unwrap().id, 1);

    // Verify Tick ACK in unreliable feedback frame carries tick == 100
    let has_ack_100 = driver.port.sent.iter().any(|(pkt, flags)| {
        if *flags != 1 {
            return false;
        }
        if let Ok(frame) = decode_frame(pkt, false) {
            if let Ok((msgs, _)) = decode_messages(&frame.body, None, None) {
                return msgs.iter().any(|m| {
                    m.message_id == 4
                        && CNetMsgTick::decode(m.body.as_slice())
                            .ok()
                            .and_then(|t| t.tick)
                            == Some(100)
                });
            }
        }
        false
    });
    assert!(has_ack_100, "expected tick ACK == 100 in feedback frame");

    // 3. Emit weapon_fire event
    let mut desc = Vec::new();
    encode_pb_varint(1, 17, &mut desc);
    encode_pb_bytes(2, b"weapon_fire", &mut desc);
    for (t, n) in [(9u64, "userid"), (1, "weapon"), (6, "silenced")] {
        let mut k = Vec::new();
        encode_pb_varint(1, t, &mut k);
        encode_pb_bytes(2, n.as_bytes(), &mut k);
        encode_pb_bytes(3, &k, &mut desc);
    }
    let mut ev_list = Vec::new();
    encode_pb_bytes(1, &desc, &mut ev_list);
    let mut ev = Vec::new();
    encode_pb_varint(2, 17, &mut ev);
    let mut k0 = Vec::new();
    encode_pb_varint(1, 9, &mut k0);
    encode_pb_varint(5, 0, &mut k0);
    encode_pb_bytes(3, &k0, &mut ev);
    let mut k1 = Vec::new();
    encode_pb_varint(1, 1, &mut k1);
    encode_pb_bytes(2, b"ak47", &mut k1);
    encode_pb_bytes(3, &k1, &mut ev);
    let mut k2 = Vec::new();
    encode_pb_varint(1, 6, &mut k2);
    encode_pb_varint(7, 0, &mut k2);
    encode_pb_bytes(3, &k2, &mut ev);

    driver
        .port
        .push_packet(pack_reliable_msgs(&[(205, ev_list), (207, ev)], 101), true);
    driver.step(250).unwrap();
    assert!(driver.emitted.iter().any(
        |e| matches!(e, DriverEmit::RawEvent(r) if r.name == "weapon_fire" && r.players.get("userid").and_then(|p| p.as_ref()).is_some())
    ));

    // 4. ID 51 World Reset: verify world increments STRICTLY ONCE (1 -> 2)
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(51, Vec::new())], 102), true);
    driver.step(260).unwrap();
    assert_eq!(driver.core.identity.world, 2);
    assert_eq!(driver.core.known_creation_sequence, 0);
    assert!(matches!(
        driver.emitted.last(),
        Some(DriverEmit::Discontinuity {
            scope: "world",
            world: 2,
            ..
        })
    ));

    // Re-init world 2 -> Signon 3,4,5 -> FULL(200)
    let mut w2_init = init_msgs;
    w2_init.push((7, make_signon(3, 7)));
    driver
        .port
        .push_packet(pack_reliable_msgs(&w2_init, 200), true);
    driver.step(270).unwrap();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(4, 7))], 200), true);
    driver.step(280).unwrap();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(5, 7))], 200), true);
    driver.step(290).unwrap();
    let mut tick200 = Vec::new();
    encode_pb_varint(1, 200, &mut tick200);
    driver.port.push_packet(
        pack_reliable_msgs(&[(4, tick200), (55, make_full_snapshot(200, &fw))], 200),
        true,
    );
    driver.step(300).unwrap();
    assert!(driver.world_sync.full_sent);
    assert!(driver.core.entities.get(1).is_some());

    // 5. Mid-packet PacketEntities failure (entity 1 succeeds, entity 2 fails) triggers recover()
    // and clears entity 1 so no half-updated state survives.
    let mut partial_bits = Vec::new();
    push_bits(&mut partial_bits, 1, 6); // delta=1 -> entity 1
    push_bits(&mut partial_bits, 2, 2); // create
    partial_bits.push(0); // class_id = 0
    push_bits(&mut partial_bits, 2, 17); // serial = 2
    push_bits(&mut partial_bits, 0, 8); // token = 0
    partial_bits.extend_from_slice(&fw);
    // Entity 2: delta=1 -> entity 2, op=0 (update unknown entity -> fails mid-packet!)
    push_bits(&mut partial_bits, 1, 6);
    push_bits(&mut partial_bits, 0, 2);

    let mut bad_pe = Vec::new();
    encode_pb_varint(2, 2, &mut bad_pe); // updated_entries = 2
    encode_pb_varint(10, 0, &mut bad_pe);
    encode_pb_varint(12, 201, &mut bad_pe);
    encode_pb_bytes(7, &pack_bits(&partial_bits), &mut bad_pe);
    encode_pb_bytes(19, &[], &mut bad_pe);
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(55, bad_pe)], 201), true);
    driver.step(310).unwrap();
    assert_eq!(driver.world_sync.recovery, RecoveryState::WaitingFull);
    assert!(!driver.world_sync.full_snapshot_processed);
    assert!(driver.core.entities.get(1).is_none());

    // Recover from a new FULL snapshot at tick 205
    let mut tick205 = Vec::new();
    encode_pb_varint(1, 205, &mut tick205);
    driver.port.push_packet(
        pack_reliable_msgs(&[(4, tick205), (55, make_full_snapshot(205, &fw))], 205),
        true,
    );
    driver.step(320).unwrap();
    assert_eq!(driver.world_sync.recovery, RecoveryState::Normal);
    assert!(driver.core.entities.get(1).is_some());

    // Verify Signon 2 and Signon 7 world resets emit discontinuity(scope="world")
    driver.emitted.clear();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(2, 7))], 206), true);
    driver.step(325).unwrap();
    assert!(driver.emitted.iter().any(|e| matches!(
        e,
        DriverEmit::Discontinuity { scope: "world", reason, world: 3 } if reason == "signon-connected"
    )));

    // Advance world 3 to Signon 3 -> 4 -> 5, then test Signon 7 (changelevel)
    let mut w3_init = build_world_init_messages(steam).0;
    w3_init.push((7, make_signon(3, 7)));
    driver
        .port
        .push_packet(pack_reliable_msgs(&w3_init, 207), true);
    driver.step(326).unwrap();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(4, 7))], 207), true);
    driver.step(327).unwrap();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(5, 7))], 207), true);
    driver.step(328).unwrap();
    let mut tick208 = Vec::new();
    encode_pb_varint(1, 208, &mut tick208);
    driver.port.push_packet(
        pack_reliable_msgs(&[(4, tick208), (55, make_full_snapshot(208, &fw))], 208),
        true,
    );
    driver.step(329).unwrap();
    driver.emitted.clear();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(7, 7))], 209), true);
    driver.step(330).unwrap();
    assert!(driver.emitted.iter().any(|e| matches!(
        e,
        DriverEmit::Discontinuity { scope: "world", reason, world: 4 } if reason == "signon-changelevel"
    )));
    // Re-establish world 4 FULL for 1038 drain test
    let mut w4_init = build_world_init_messages(steam).0;
    w4_init.push((7, make_signon(3, 7)));
    driver
        .port
        .push_packet(pack_reliable_msgs(&w4_init, 210), true);
    driver.step(331).unwrap();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(4, 7))], 210), true);
    driver.step(332).unwrap();
    driver
        .port
        .push_packet(pack_reliable_msgs(&[(7, make_signon(5, 7))], 210), true);
    driver.step(333).unwrap();
    let mut tick210 = Vec::new();
    encode_pb_varint(1, 210, &mut tick210);
    driver.port.push_packet(
        pack_reliable_msgs(&[(4, tick210), (55, make_full_snapshot(210, &fw))], 210),
        true,
    );
    driver.step(334).unwrap();
    assert!(driver.world_sync.full_sent);

    // 6. 1038 clean drain without manual full_sent hack!
    driver.port.state = 6;
    driver.port.remote_end_reason = 1038;
    driver.port.failure = 7;
    driver.step(335).unwrap();
    assert!(driver.done());
    assert!(driver.drain_completed);
    assert_eq!(driver.reason.as_deref(), Some("source-hltv-stop"));
}

#[test]
fn test_auth2_handshake() {
    let port = MockPort::new();
    let mut driver =
        ObserverDriver::new(port, 14191, SecretBytes::new(b"pw123".to_vec()), 1, 0).unwrap();

    driver.step(10).unwrap();
    let ch = make_challenge(2, 0x11223344, 90071996842377217, b"connect0x00000000");
    driver.port.push_packet(ch, false);
    driver.step(20).unwrap();
    assert!(driver.port.auth2_accepted);
    assert_eq!(driver.phase, DriverPhase::Connection);

    driver.port.push_packet(make_connection_inner(), false);
    driver.step(30).unwrap();
    assert_eq!(driver.phase, DriverPhase::Channel);
}

#[test]
fn test_stdin_eof_stop_exits_stopped() {
    let input = b"{\"endpoint\":\"127.0.0.1:27020\",\"password\":\"secret\"}\n";
    let mut cur = Cursor::new(&input[..]);
    let mut cfg = read_managed_config(&mut cur).unwrap();
    assert_eq!(cfg.endpoint, "127.0.0.1:27020");
    cfg.password.zeroize();

    let port = MockPort::new();
    let mut driver = ObserverDriver::new(port, 14191, SecretBytes::default(), 1, 0).unwrap();
    let stop_flag = AtomicBool::new(true);
    let mut sink = SyncJsonlSink::new(Vec::<u8>::new());
    let mut last_health = None;
    let exit = run_single_attempt(
        &mut driver,
        &mut sink,
        None,
        &stop_flag,
        None,
        &Instant::now(),
        &mut last_health,
        0,
        false,
        None,
    )
    .unwrap();
    assert!(matches!(exit, AttemptExit::OwnerStopped { .. }));
    assert_eq!(
        decide_recovery(&exit),
        RecoveryAction::Stopped("owner-stopped".into())
    );
}

#[test]
fn test_health_and_report_v3_contract() {
    let h = HealthV3 {
        r#type: "cs2-observer-health/3",
        channel: 1,
        world: 1,
        state: "receiving",
        reason: "receiving".into(),
        reconnects: 0,
        retry_in_ms: None,
        sdk_queue_age_us: Some(500),
        sdk_max_age_us: Some(500),
        decode_us: Some(42),
        decode_max_us: Some(20),
        committed_tick: Some(100),
        last_fault: None,
    };
    let h_json = serde_json::to_value(&h).unwrap();
    assert_eq!(h_json["type"], "cs2-observer-health/3");
    assert_eq!(h_json["state"], "receiving");
    assert!(h_json.get("source").is_none());
    assert!(h_json.get("ready").is_none());
    assert!(h_json.get("waitReason").is_none());

    let r = ReportV3 {
        schema: "cs2-observer-report/3",
        outcome: "closed",
        reason: "source-hltv-stop".into(),
        channel: 1,
        world: 1,
        last_output_sequence: 10,
        reconnects: 0,
        session_decode_us: 62,
        session_decode_max_us: 42,
        native_boot_code: None,
        steam_init_result: None,
        phase: Some("closed".into()),
        last_fault: None,
        faults: Vec::new(),
        health: Some(h),
    };
    let r_json = serde_json::to_value(&r).unwrap();
    assert_eq!(r_json["schema"], "cs2-observer-report/3");
    assert_eq!(r_json["outcome"], "closed");
    assert_eq!(r_json["sessionDecodeUs"], 62);
    assert_eq!(r_json["sessionDecodeMaxUs"], 42);
    assert!(r_json.get("source").is_none());
    assert!(r_json.get("cleanupCompleted").is_none());
    assert!(r_json.get("reportWritten").is_none());
    assert!(r_json.get("nativeBootCode").is_none());
    assert!(r_json.get("steamInitResult").is_none());
}

#[test]
fn test_terminal_report_keeps_session_decode_stats_when_last_window_is_empty() {
    let report = ReportV3 {
        schema: "cs2-observer-report/3",
        outcome: "stopped",
        reason: "owner-stopped".into(),
        channel: 1,
        world: 1,
        last_output_sequence: 2,
        reconnects: 0,
        session_decode_us: 120,
        session_decode_max_us: 48,
        native_boot_code: None,
        steam_init_result: None,
        phase: Some("closed".into()),
        last_fault: None,
        faults: Vec::new(),
        health: Some(HealthV3 {
            r#type: "cs2-observer-health/3",
            channel: 1,
            world: 1,
            state: "ended",
            reason: "owner-stopped".into(),
            reconnects: 0,
            retry_in_ms: None,
            sdk_queue_age_us: None,
            sdk_max_age_us: None,
            decode_us: None,
            decode_max_us: None,
            committed_tick: None,
            last_fault: None,
        }),
    };

    let json = serde_json::to_value(report).unwrap();
    assert!(json["health"]["decodeUs"].is_null());
    assert!(json["health"]["decodeMaxUs"].is_null());
    assert_eq!(json["sessionDecodeUs"], 120);
    assert_eq!(json["sessionDecodeMaxUs"], 48);
}

#[test]
fn test_session_decode_stats_accumulate_across_reconnect_attempts() {
    let mut attempt1 =
        ObserverDriver::new(MockPort::new(), 14191, SecretBytes::default(), 1, 0).unwrap();
    attempt1.phase = DriverPhase::Channel;
    let epoch = Instant::now();
    let mut tick = Vec::new();
    encode_pb_varint(1, 100, &mut tick);
    attempt1
        .port
        .push_packet(pack_reliable_msgs(&[(4, tick)], 100), true);
    attempt1.step(0).unwrap();

    let stop_attempt1 = AtomicBool::new(false);
    let mut sink = SyncJsonlSink::new(Vec::<u8>::new());
    let mut health = None;
    let attempt1_exit = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            stop_attempt1.store(true, Ordering::SeqCst);
        });
        run_single_attempt(
            &mut attempt1,
            &mut sink,
            None,
            &stop_attempt1,
            None,
            &epoch,
            &mut health,
            0,
            false,
            None,
        )
        .unwrap()
    });
    assert!(matches!(attempt1_exit, AttemptExit::OwnerStopped { .. }));
    let attempt1_health = health
        .as_ref()
        .expect("attempt 1 should refresh its health window");
    assert!(attempt1_health.decode_us.is_some());
    assert_eq!(attempt1_health.decode_us, Some(attempt1.session_decode_us));
    assert_eq!(
        attempt1_health.decode_max_us,
        Some(attempt1.session_decode_max_us)
    );
    let attempt1_session_decode_us = attempt1.session_decode_us;
    let attempt1_session_decode_max_us = attempt1.session_decode_max_us;

    // Match the supervisor handoff into the newly constructed driver after reconnect.
    let mut attempt2 =
        ObserverDriver::new(MockPort::new(), 14191, SecretBytes::default(), 2, 0).unwrap();
    attempt2.phase = DriverPhase::Channel;
    let epoch = Instant::now();
    attempt2.session_decode_us = attempt1.session_decode_us;
    attempt2.session_decode_max_us = attempt1.session_decode_max_us;
    let mut tick = Vec::new();
    encode_pb_varint(1, 200, &mut tick);
    attempt2
        .port
        .push_packet(pack_reliable_msgs(&[(4, tick)], 200), true);
    attempt2.step(0).unwrap();
    let attempt2_decode_us = attempt2.window_decode_us;
    let attempt2_decode_max_us = attempt2.window_max_decode_us.unwrap();
    assert!(attempt2_decode_us > 0);

    let stop_attempt2 = AtomicBool::new(false);
    let attempt2_exit = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(1100));
            stop_attempt2.store(true, Ordering::SeqCst);
        });
        run_single_attempt(
            &mut attempt2,
            &mut sink,
            None,
            &stop_attempt2,
            None,
            &epoch,
            &mut health,
            1,
            true,
            None,
        )
        .unwrap()
    });
    assert!(matches!(attempt2_exit, AttemptExit::OwnerStopped { .. }));
    let attempt2_window = health
        .as_ref()
        .expect("attempt 2 should refresh its health windows");
    assert_eq!(attempt2_window.decode_us, None);
    assert_eq!(attempt2_window.decode_max_us, None);
    let report = ReportV3 {
        schema: "cs2-observer-report/3",
        outcome: "stopped",
        reason: "owner-stopped".into(),
        channel: 2,
        world: attempt2.core.identity.world,
        last_output_sequence: 0,
        reconnects: 1,
        session_decode_us: attempt2.session_decode_us,
        session_decode_max_us: attempt2.session_decode_max_us,
        native_boot_code: None,
        steam_init_result: None,
        phase: Some(attempt2.phase.as_str().into()),
        last_fault: None,
        faults: Vec::new(),
        health,
    };
    let report_json = serde_json::to_value(report).unwrap();
    assert_eq!(
        report_json["sessionDecodeUs"],
        attempt1_session_decode_us + attempt2_decode_us
    );
    assert_eq!(
        report_json["sessionDecodeMaxUs"],
        attempt1_session_decode_max_us.max(attempt2_decode_max_us)
    );
    assert!(report_json["health"]["decodeUs"].is_null());
    assert!(report_json["health"]["decodeMaxUs"].is_null());
}

#[test]
fn test_recovery_decisions_v3() {
    let clean = AttemptExit::CleanSourceStop {
        phase: "closed".into(),
        native_failure: Some(7),
        remote_end_reason: Some(1038),
        reached_full: true,
        ready_duration_ms: 5000,
    };
    assert_eq!(decide_recovery(&clean), RecoveryAction::Close);

    let transient = AttemptExit::Fault {
        category: AttemptCategory::TransientFault,
        reason: "phase-timeout".into(),
        phase: "challenge".into(),
        native_failure: Some(7),
        remote_end_reason: Some(0),
        reached_full: false,
        ready_duration_ms: 0,
    };
    assert_eq!(decide_recovery(&transient), RecoveryAction::Retry);

    let terminal = AttemptExit::Fault {
        category: AttemptCategory::TerminalFault,
        reason: "connection-timeout".into(),
        phase: "connection".into(),
        native_failure: Some(7),
        remote_end_reason: Some(0),
        reached_full: false,
        ready_duration_ms: 0,
    };
    assert_eq!(
        decide_recovery(&terminal),
        RecoveryAction::Fail("connection-timeout".into())
    );
}

#[test]
fn test_classify_session_error_first_connection_timeout_vs_reconnect() {
    // First connection (!has_ever_full) timeout in Connection phase -> TerminalFault (fast fail)
    assert_eq!(
        classify_session_error(
            &SessionError::PhaseTimeout,
            DriverPhase::Connection,
            7,
            false
        ),
        AttemptCategory::TerminalFault
    );
    // After ever_full (has_ever_full = true), Connection timeout -> TransientFault (reconnect)
    assert_eq!(
        classify_session_error(
            &SessionError::PhaseTimeout,
            DriverPhase::Connection,
            7,
            true
        ),
        AttemptCategory::TransientFault
    );
    // Transport/Challenge/Ticket timeouts and NativeSessionClosed -> TransientFault
    assert_eq!(
        classify_session_error(
            &SessionError::PhaseTimeout,
            DriverPhase::Transport,
            7,
            false
        ),
        AttemptCategory::TransientFault
    );
    assert_eq!(
        classify_session_error(
            &SessionError::PhaseTimeout,
            DriverPhase::Challenge,
            7,
            false
        ),
        AttemptCategory::TransientFault
    );
    assert_eq!(
        classify_session_error(
            &SessionError::NativeSessionClosed,
            DriverPhase::Transport,
            7,
            false
        ),
        AttemptCategory::TransientFault
    );
    assert_eq!(
        classify_session_error(
            &SessionError::Native("native-receive-failed".into()),
            DriverPhase::Channel,
            0,
            false
        ),
        AttemptCategory::TransientFault
    );
    assert_eq!(
        classify_session_error(
            &SessionError::Native("other-native".into()),
            DriverPhase::Channel,
            0,
            false
        ),
        AttemptCategory::TerminalFault
    );
}

#[test]
fn test_native_start_error_report_v3_fields() {
    let err = NativeStartError {
        boot_code: 12,
        init_result: 34,
    };
    let reason = err.to_string();
    assert_eq!(reason, "native-start-failed");

    let summary = FaultSummary {
        channel: 1,
        reason: reason.clone(),
        phase: "transport".into(),
        native_failure: None,
        remote_end_reason: None,
    };
    let report = ReportV3 {
        schema: "cs2-observer-report/3",
        outcome: "failed",
        reason,
        channel: 1,
        world: 1,
        last_output_sequence: 1,
        reconnects: 0,
        session_decode_us: 0,
        session_decode_max_us: 0,
        native_boot_code: Some(err.boot_code),
        steam_init_result: Some(err.init_result),
        phase: Some("transport".into()),
        last_fault: Some(summary.clone()),
        faults: vec![summary],
        health: None,
    };
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["reason"], "native-start-failed");
    assert_eq!(json["nativeBootCode"], 12);
    assert_eq!(json["steamInitResult"], 34);
    assert_eq!(json["lastFault"]["reason"], "native-start-failed");
}

#[test]
fn test_spawn_stop_watcher_waits_for_eof_not_single_byte() {
    use std::io::Read;
    use std::sync::{mpsc, Arc};

    struct ChannelReader {
        rx: mpsc::Receiver<u8>,
    }
    impl Read for ChannelReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(b) => {
                    buf[0] = b;
                    Ok(1)
                }
                Err(_) => Ok(0),
            }
        }
    }

    let (tx, rx) = mpsc::channel();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let handle = spawn_stop_watcher(ChannelReader { rx }, stop_flag.clone());

    // Extra bytes without EOF must NOT trigger stop
    tx.send(b'x').unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    assert!(!stop_flag.load(std::sync::atomic::Ordering::SeqCst));

    // Closing sender (EOF) triggers stop
    drop(tx);
    handle.join().unwrap();
    assert!(stop_flag.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn test_native_auth_security_failures_are_terminal_with_clear_reason() {
    for (code, expected_reason) in [
        (2, "native-authentication-failed"),
        (4, "native-untrusted-peer"),
        (5, "native-ticket-failed"),
    ] {
        assert_eq!(
            classify_session_error(
                &SessionError::NativeSessionClosed,
                DriverPhase::Transport,
                code,
                false
            ),
            AttemptCategory::TerminalFault
        );
        assert_eq!(
            classify_session_error(
                &SessionError::Native("native-receive-failed".into()),
                DriverPhase::Channel,
                code,
                true
            ),
            AttemptCategory::TerminalFault
        );
        assert_eq!(
            session_error_reason(
                &SessionError::NativeSessionClosed,
                DriverPhase::Transport,
                code,
                false
            ),
            expected_reason
        );
    }

    // Timeout (6) and disconnected (7) remain transient
    for code in [6, 7] {
        assert_eq!(
            classify_session_error(
                &SessionError::NativeSessionClosed,
                DriverPhase::Transport,
                code,
                false
            ),
            AttemptCategory::TransientFault
        );
    }
}

#[test]
fn test_finalize_managed_exit_decouples_report_write_from_exit_code() {
    let missing_dir = std::env::temp_dir().join(format!(
        "cs2_obs_nonexistent_report_dir_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&missing_dir);

    for outcome in ["closed", "stopped"] {
        let report = ReportV3 {
            schema: "cs2-observer-report/3",
            outcome,
            reason: "ok".into(),
            channel: 1,
            world: 1,
            last_output_sequence: 0,
            reconnects: 0,
            session_decode_us: 0,
            session_decode_max_us: 0,
            native_boot_code: None,
            steam_init_result: None,
            phase: Some("closed".into()),
            last_fault: None,
            faults: Vec::new(),
            health: None,
        };
        assert!(
            finalize_managed_exit(&missing_dir, &report).is_ok(),
            "outcome={outcome} must still return Ok(()) when report.json cannot be written"
        );
    }

    let failed_report = ReportV3 {
        schema: "cs2-observer-report/3",
        outcome: "failed",
        reason: "native-authentication-failed".into(),
        channel: 1,
        world: 1,
        last_output_sequence: 0,
        reconnects: 0,
        session_decode_us: 0,
        session_decode_max_us: 0,
        native_boot_code: None,
        steam_init_result: None,
        phase: Some("transport".into()),
        last_fault: None,
        faults: Vec::new(),
        health: None,
    };
    let err = finalize_managed_exit(&missing_dir, &failed_report).unwrap_err();
    assert_eq!(err.reason, "native-authentication-failed");
    assert!(!err.report_written);
}

#[test]
fn test_residence_us_includes_post_dequeue_to_sink_elapsed_time() {
    let mut port = MockPort::new();
    let mut desc = Vec::new();
    encode_pb_varint(1, 17, &mut desc);
    encode_pb_bytes(2, b"round_start", &mut desc);
    let mut ev_list = Vec::new();
    encode_pb_bytes(1, &desc, &mut ev_list);

    let mut ev = Vec::new();
    encode_pb_varint(2, 17, &mut ev);

    port.inbound.push_back(ReceivedPacket {
        data: pack_reliable_msgs(&[(205, ev_list), (207, ev)], 10),
        reliable: true,
        dequeue_ns: 0,
        sdk_queue_age_us: Some(500),
    });

    let mut driver = ObserverDriver::new(port, 14191, SecretBytes::default(), 1, 0).unwrap();
    driver.phase = DriverPhase::Channel;
    // Simulate 5ms elapsed since epoch (dequeue_ns = 0) before sink write
    let epoch = Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(5));

    // Set stop_flag after receiving the packet by closing port to 1038 after first step,
    // or use a short deadline that triggers right after the first loop iteration.
    let stop_flag = AtomicBool::new(false);
    let deadline = Some(Instant::now() + std::time::Duration::from_millis(10));
    let mut out_buf = Vec::<u8>::new();
    let mut sink = SyncJsonlSink::new(&mut out_buf);
    let mut last_health = None;

    let exit = run_single_attempt(
        &mut driver,
        &mut sink,
        None,
        &stop_flag,
        deadline,
        &epoch,
        &mut last_health,
        0,
        false,
        None,
    )
    .unwrap();
    assert!(matches!(exit, AttemptExit::DurationLimit { .. }));

    let line = String::from_utf8(out_buf).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
    assert_eq!(parsed["kind"], "event");
    assert_eq!(parsed["name"], "round_start");
    let res_us = parsed["residenceUs"].as_u64().unwrap();
    assert!(
        res_us >= 4500,
        "residenceUs ({res_us}) should include sdk_queue_age_us (500) + post-dequeue wait (>= 4000us)"
    );
}

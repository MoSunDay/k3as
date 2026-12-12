use super::*;

fn ann(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn parse_subnet_env_reads_standard_flannel_file() {
    let body = "\
FLANNEL_NETWORK=10.244.0.0/16
FLANNEL_SUBNET=10.244.1.1/24
FLANNEL_MTU=1450
FLANNEL_IPMASQ=true
";
    let parsed = parse_subnet_env(body).expect("parse subnet.env");
    assert_eq!(parsed.gw_ip, Ipv4Addr::new(10, 244, 1, 1));
    assert_eq!(parsed.prefix_len, 24);
    assert_eq!(parsed.mtu, 1450);
}

#[test]
fn parse_subnet_env_rejects_missing_or_bad_cidr() {
    assert!(parse_subnet_env("FLANNEL_MTU=1500\n").is_err());
    assert!(parse_subnet_env("FLANNEL_SUBNET=10.244.0.1\n").is_err());
    assert!(parse_subnet_env("FLANNEL_SUBNET=10.244.0.1/32\n").is_err());
    assert!(parse_subnet_env("FLANNEL_SUBNET=not-an-ip/24\n").is_err());
}

#[test]
fn ipam_allocates_sequential_skips_gw_and_reuses_released() {
    let subnet = FlannelSubnet {
        gw_ip: Ipv4Addr::new(10, 244, 0, 1),
        prefix_len: 24,
        mtu: 1500,
    };
    let mut state = IpamState::default();
    let l1 = allocate_in_state(&mut state, &subnet, "sb-00000001").unwrap();
    let l2 = allocate_in_state(&mut state, &subnet, "sb-00000002").unwrap();
    assert_eq!(l1.ip, "10.244.0.2");
    assert_eq!(l2.ip, "10.244.0.3");
    assert_eq!(
        allocate_in_state(&mut state, &subnet, "sb-00000001").unwrap(),
        l1
    );
    assert_eq!(release_in_state(&mut state, "sb-00000001"), Some(l1));
    let l3 = allocate_in_state(&mut state, &subnet, "sb-00000003").unwrap();
    assert_eq!(l3.ip, "10.244.0.2");
}

#[test]
fn ipam_reports_exhaustion_on_tiny_subnet() {
    let subnet = FlannelSubnet {
        gw_ip: Ipv4Addr::new(10, 244, 9, 1),
        prefix_len: 30,
        mtu: 1500,
    };
    let mut state = IpamState::default();
    let first = allocate_in_state(&mut state, &subnet, "sb-a").unwrap();
    assert_eq!(first.ip, "10.244.9.2");
    assert!(allocate_in_state(&mut state, &subnet, "sb-b").is_err());
}

#[test]
fn veth_name_stays_within_linux_ifnamsiz() {
    let name = veth_name_for("sb-18f05eada18020d6001d");
    assert!(name.len() <= 15, "veth name too long: {name}");
    assert!(name.starts_with("veth"));
    assert_eq!(name, "veth20d6001d");
}

#[test]
fn use_pod_netns_honors_q52_q60_and_host_network_annotation() {
    assert!(!use_pod_netns(false, false, &ann(&[])));
    assert!(!use_pod_netns(true, true, &ann(&[])));
    assert!(!use_pod_netns(
        true,
        false,
        &ann(&[(HOST_NETWORK_ANNOTATION, "true")])
    ));
    assert!(use_pod_netns(true, false, &ann(&[])));
    assert!(use_pod_netns(
        true,
        false,
        &ann(&[(HOST_NETWORK_ANNOTATION, "false")])
    ));
}

#[test]
fn ledger_round_trips_atomically() {
    let dir = std::env::temp_dir().join(format!("init-pro-ipam-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("ipam-ledger.json");
    let subnet = FlannelSubnet {
        gw_ip: Ipv4Addr::new(10, 244, 2, 1),
        prefix_len: 24,
        mtu: 1500,
    };
    let mut ledger = IpamLedger::open(path.clone());
    let l1 = allocate_in_state(&mut ledger.state, &subnet, "sb-1").unwrap();
    ledger.save().unwrap();

    let reloaded = IpamLedger::open(path);
    assert_eq!(reloaded.state.leases.get("sb-1"), Some(&l1));
    let _ = std::fs::remove_dir_all(&dir);
}

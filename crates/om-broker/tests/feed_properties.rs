//! The price feed is input from outside. No bytes may crash the daemon or invent a price.

use chrono::Utc;
use om_broker::parse_kite_binary_frame;
use proptest::prelude::*;
use rust_decimal::Decimal;

/// A well-formed frame around packets of the given lengths, with random contents.
fn framed(packets: &[Vec<u8>]) -> Vec<u8> {
    let mut frame = (packets.len() as u16).to_be_bytes().to_vec();
    for packet in packets {
        frame.extend((packet.len() as u16).to_be_bytes());
        frame.extend(packet);
    }
    frame
}

fn any_packet() -> impl Strategy<Value = Vec<u8>> {
    let length = prop_oneof![
        Just(8usize),
        Just(28),
        Just(32),
        Just(44),
        Just(184),
        0usize..200
    ];
    length.prop_flat_map(|n| proptest::collection::vec(any::<u8>(), n))
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(4_000) })]

    #[test]
    fn random_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..600)) {
        let _ = parse_kite_binary_frame(&bytes, Utc::now());
    }

    #[test]
    fn every_packet_is_counted_and_no_price_is_negative(
        packets in proptest::collection::vec(any_packet(), 1..8)
    ) {
        let result = parse_kite_binary_frame(&framed(&packets), Utc::now()).unwrap();
        prop_assert_eq!(
            result.ticks.len() + result.skipped_unknown_packets + result.skipped_invalid_packets,
            packets.len()
        );
        for tick in &result.ticks {
            prop_assert!(tick.last_price.as_decimal() >= Decimal::ZERO, "{:?}", tick);
        }
    }

    #[test]
    fn a_cut_frame_is_refused(
        packets in proptest::collection::vec(any_packet(), 1..5),
        cut in any::<prop::sample::Index>(),
    ) {
        let frame = framed(&packets);
        let kept = 2 + cut.index(frame.len() - 2);
        prop_assert!(parse_kite_binary_frame(&frame[..kept], Utc::now()).is_err());
    }
}

//! Blend-0 golden: the signed survey parsed from a pre-v2 fixture serialises with the
//! same semantic value and without either v2 key.
use nxr_sdk::weights_schema::WeightsFile;
use serde_json::Value;

#[test]
fn blend0_survey_round_trips_without_new_keys() {
    let raw = include_str!("fixtures/blend0/ticker_params.json");
    let w: WeightsFile = serde_json::from_str(raw).expect("pre-v2 fixture parses");
    let out = serde_json::to_string(&w).expect("serialises");
    assert!(!out.contains("pool_depth_usd"), "omitted at 0: {out}");
    assert!(!out.contains("pool_depth_blend"), "omitted at 0: {out}");
    let a: Value = serde_json::from_str(raw).unwrap();
    let b: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(a, b, "blend-0 survey changes no field vs the pre-v2 fixture");
}

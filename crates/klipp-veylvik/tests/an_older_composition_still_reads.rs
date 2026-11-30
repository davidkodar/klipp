//! A composition saved before a Veylvik node type's version went up reads,
//! upgraded: Footage went to version 2 (HDR reference white), and every
//! project's compositions saved before it were refused as "invalid
//! identity or version", their clips showing their plain media.

#[test]
fn a_version_1_footage_composition_reads_and_is_upgraded() {
    let bytes = include_bytes!("v1_footage_composition.json");
    let plain: Result<klipp_veylvik::Composition, _> = serde_json::from_slice::<klipp_veylvik::Composition>(bytes).map_err(|e| e.to_string()).and_then(|c| c.validate().map(|_| c).map_err(|e| e.to_string()));
    assert!(plain.is_err(), "read as it is stored it is refused; this test keeps the upgrade honest");
    let c = klipp_veylvik::read_composition(bytes).expect("upgraded and read");
    let node = c.nodes.values().next().unwrap();
    assert_eq!(node.version, node.operation.descriptor().version, "the footage node is at this Veylvik's version");
}

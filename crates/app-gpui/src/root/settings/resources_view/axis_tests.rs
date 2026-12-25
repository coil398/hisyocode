use super::*;

#[test]
fn axis_labels_use_round_values_and_one_unit() {
    let gib = 1024. * 1024. * 1024.;
    let top = nice_memory(39.17 * gib);
    assert_eq!(memory_axis(top, top), "40 GiB");
    assert_eq!(memory_axis(0., top), "0 GiB");
    let top = nice_memory(300. * 1024. * 1024.);
    assert_eq!(memory_axis(top, top), "400 MiB");
    assert_eq!(nice_ceil(100.), 100.);
    assert_eq!(nice_ceil(130.), 200.);
}

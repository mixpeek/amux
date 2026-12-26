//! What `amux feature new` writes has to be a declaration that works, or the first thing a newcomer tries fails.

use amux_core::feature::Feature;

#[test]
fn the_example_the_command_writes_is_a_good_declaration() {
    let cli = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../amux")).unwrap();
    let from = cli.find("cat > \"$a/feature.json\" <<'JSON'\n").expect("the command writes an example") + "cat > \"$a/feature.json\" <<'JSON'\n".len();
    let example = &cli[from..from + cli[from..].find("\nJSON\n").unwrap()];
    let f = Feature::parse(example).unwrap();
    assert!(f.actions.len() >= 3);
}

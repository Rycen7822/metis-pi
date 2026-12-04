fn main() {
    let manifest = metis_tui_protocol::schema_manifest();
    println!("{}", serde_json::to_string(&manifest).expect("serialize schema manifest"));
}

pub fn skip_service(name: &str) {
    assert!(
        std::env::var_os("DUMPER_REQUIRE_TEST_SERVICES").is_none(),
        "Required test service {name} failed to start"
    );
    eprintln!("Skipping test because {name} is unavailable");
}

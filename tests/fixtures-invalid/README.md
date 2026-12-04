# fixtures-invalid

One folder per droplet the engine must refuse on load. The test
`load_rules_tests::test_t49_fixtures_load_and_invalid_fixtures_refused`
(`core/src/core/droplet.rs`) loads each `<case>/droplet.yaml` and checks the
reason it names; a new case needs its line there.

Loading only parses: no payload, patch file or target named here is opened.
Generic values only.

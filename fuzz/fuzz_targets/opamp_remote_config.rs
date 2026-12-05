//! The remote configuration document a server sends: parsing never
//! panics, and a document that parses writes back to one that parses the
//! same.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oxtel_opamp::RemoteConfig;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(config) = RemoteConfig::parse(text) {
        let again = RemoteConfig::parse(&config.to_yaml()).expect("its own document parses");
        assert_eq!(again, config);
    }
});

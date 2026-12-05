//! A server's OpAMP message, as an HTTP response body and as a WebSocket
//! message, taken in by the client: decoding it, applying any remote
//! configuration in it and reporting back never panics, whatever the
//! bytes.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    oxtel_opamp::fuzzing::server_message(data);
});

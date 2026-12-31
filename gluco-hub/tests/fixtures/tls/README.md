# TLS test fixtures

`untrusted-cert.pem` and `untrusted-key.pem` are a self-signed
`CN=localhost` certificate and matching private key used only to verify that
the MQTT sink rejects an untrusted broker certificate in tests. They are
intentionally public test data with no production trust, not a leaked secret.

The key is not generated at test runtime to keep the test deterministic and
avoid adding a certificate-generation dependency. If this fixture is ever
reused outside tests, generate a fresh key instead.

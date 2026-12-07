"""Loopback-free HTTPS fixture for the existing Nightscout read-only probe."""

import http.server
import pathlib
import ssl
import sys


class Fixture(http.server.HTTPServer):
    def get_request(self):
        connection, address = super().get_request()
        try:
            connection.settimeout(4)
            return tls.wrap_socket(connection, server_side=True), address
        except ssl.SSLError as error:
            connection.close()
            if error.reason == "TLSV1_ALERT_UNKNOWN_CA":
                print("client rejected CA", flush=True)
            raise


class Entries(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/api/v1/entries.json?count=1":
            self.send_error(404)
            return
        response = b'[{"date":1700000000123}]'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)


directory = pathlib.Path(sys.argv[2])
tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
tls.load_cert_chain(directory / "server.pem", directory / "server.key")
with Fixture((sys.argv[1], 0), Entries) as fixture:
    print(f"port={fixture.server_port}", flush=True)
    fixture.serve_forever()

{ lib, rustPlatform, curl, cacert }:

rustPlatform.buildRustPackage {
  pname = "jpdbalt";
  version = "0.1.0";

  # Code only: archives, databases and docs never enter the source closure.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [ ../Cargo.toml ../Cargo.lock ../src ../tests ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  # Real-archive tests skip without archives; never let them reach a local copy.
  # `jpdbalt sources fetch` runs this curl with this CA bundle (unless the caller sets
  # CURL_CA_BUNDLE/SSL_CERT_FILE), so it works without a host curl or system CA store.
  env = {
    JPDBALT_SOURCES = "/var/empty";
    JPDBALT_CURL = lib.getExe curl;
    JPDBALT_CA_BUNDLE = "${cacert}/etc/ssl/certs/ca-bundle.crt";
  };

  meta = {
    description = "Local Japanese dictionary CLI and loopback JSON server";
    mainProgram = "jpdbalt";
    platforms = lib.platforms.linux;
  };
}

{ lib, rustPlatform }:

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
  env.JPDBALT_SOURCES = "/var/empty";

  meta = {
    description = "Local Japanese dictionary CLI and loopback JSON server";
    mainProgram = "jpdbalt";
    platforms = lib.platforms.linux;
  };
}

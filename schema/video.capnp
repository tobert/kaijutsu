@0xca0f30039c0e091e;

using Common = import "/common.capnp";

# Kaijutsu Video Rig RPC Schema (reserved)
# Carried exclusively on the `kaijutsu-video` SSH subsystem. Handshake admits
# `KeyRole::Video` and `KeyRole::User` keys only. Deliberately carries no bulk
# media frames until video transport lands.

interface VideoWorld {
  whoami @0 () -> (identity :Common.Identity);

  # Refuses a different protocol major (schema/README.md).
  bindVideo @1 (trace :Common.TraceContext, protocolMajor :UInt32)
      -> (video :Video, kernelId :Data);
}

interface Video {
  # Next free ordinal: 1. Reserved namespace for capture/display rigs.
  ping @0 (trace :Common.TraceContext)
      -> (kernelId :Data, serverTimeNs :UInt64);
}

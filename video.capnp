@0xca0f30039c0e091e;

using Common = import "/common.capnp";

# Kaijutsu Video Rig RPC Schema (Protocol v2 — Reserved)
# Carried exclusively on the `kaijutsu-video` SSH subsystem. Handshake admits
# `KeyRole::Video` and `KeyRole::User` keys only. Deliberately carries no bulk
# media frames until video transport lands.

interface VideoWorld {
  whoami @0 () -> (identity :Common.Identity);

  # Exact VIDEO_WIRE_VERSION match required; mismatch returns both versions.
  bindVideo @1 (trace :Common.TraceContext, wireVersion :UInt32)
      -> (video :Video, kernelId :Data, wireVersion :UInt32);
}

interface Video {
  # Next free ordinal: 1. Reserved namespace for capture/display rigs.
  ping @0 (trace :Common.TraceContext)
      -> (kernelId :Data, serverTimeMs :UInt64, serverTimeNs :UInt64);
}

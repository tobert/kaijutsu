@0xde3fefced2144acf;

# A read-only probe on kaijutsu-xr. Success proves a round trip on this
# channel, not an ongoing registration. No identity comes from the payload.
interface XrHost {
  # One probe per channel. A version mismatch fails before inspect.
  probe @0 (wireVersion :UInt32, headset :Headset) -> (wireVersion :UInt32);
}

interface Headset {
  # Check the host version before disclosing a snapshot.
  inspect @0 (wireVersion :UInt32) -> (scene :SceneState);
}

struct SceneState {
  calm @0 :Bool;          # True while the local calm hold is active.
  distanceStep @1 :UInt8; # Panel distance on the headset's 1..9 scale, not metres.
}

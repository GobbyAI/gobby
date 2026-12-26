use crate::stt::artifact::PinnedArtifact;

const REPOSITORY: &str = "Qwen/Qwen3-TTS-12Hz-0.6B-Base";
const REVISION: &str = "5d83992436eae1d760afd27aff78a71d676296fc";

// Keep the primary weights first for the current local provisioning probe.
pub(super) const MODEL_PINS: &[(PinnedArtifact, u64)] = &[
    pin(
        "model.safetensors",
        1_829_344_272,
        "180b3b10eb1c9f1b4db7806d5475bae3071c0243c299d49926bab1da3b6946f6",
    ),
    pin(
        "config.json",
        4_494,
        "2e714c787c8edb98b05432685cddb634add2de4d4e645f653d68251ef72ba011",
    ),
    pin(
        "merges.txt",
        1_671_839,
        "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3",
    ),
    pin(
        "speech_tokenizer/config.json",
        2_336,
        "ee65bb901c876664ab8707c487157aa1a6ee57c65969b28fb5ec9dc211e68167",
    ),
    pin(
        "speech_tokenizer/model.safetensors",
        682_293_092,
        "836b7b357f5ea43e889936a3709af68dfe3751881acefe4ecf0dbd30ba571258",
    ),
    pin(
        "tokenizer_config.json",
        7_344,
        "dc3c31c3bdaedd5016382bb3cbe07323026775ad51f5a4fb564505992ae4a670",
    ),
    pin(
        "vocab.json",
        2_776_833,
        "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
    ),
];

const fn pin(filename: &'static str, bytes: u64, sha256: &'static str) -> (PinnedArtifact, u64) {
    (
        PinnedArtifact {
            repository: REPOSITORY,
            revision: REVISION,
            filename,
            sha256,
        },
        bytes,
    )
}

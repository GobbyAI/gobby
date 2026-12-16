use gobby_voice::stt::artifact::{ArtifactRequest, metadata_url};

#[test]
fn resolves_model_and_alias_at_pinned_revision() {
    let base = metadata_url(ArtifactRequest::Model("base")).expect("pinned base URL");
    assert_eq!(
        base.as_str(),
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/fb5ed9369c26eaf08392504d8446da431e0fffb9/ggml-base.bin"
    );

    let alias = metadata_url(ArtifactRequest::Model("turbo")).expect("pinned alias URL");
    assert_eq!(
        alias.as_str(),
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/fb5ed9369c26eaf08392504d8446da431e0fffb9/ggml-large-v3-turbo.bin"
    );
}

#[test]
fn resolves_fixed_vad_at_its_own_pinned_revision() {
    let vad = metadata_url(ArtifactRequest::Vad).expect("pinned VAD URL");
    assert_eq!(
        vad.as_str(),
        "https://huggingface.co/ggml-org/whisper-vad/resolve/e5614ed76a5dd4b03fad5068c89efcd2617a9d1e/ggml-silero-v5.1.2.bin"
    );
}

#[test]
fn refuses_unpinned_model_names_and_paths() {
    for model in ["distil-large-v3", "../base", "https://huggingface.co/base"] {
        assert!(metadata_url(ArtifactRequest::Model(model)).is_none());
    }
}

# Vendored Crane Qwen3-TTS Base source

The MIT [license](LICENSE) and its copyright notice apply to the imported code.
The public upstream is [lucasjinreal/Crane](https://github.com/lucasjinreal/Crane)
at `55835189af0848a180e6ed70313d59272e7c92a1`. The import uses
[GobbyAI/Crane](https://github.com/GobbyAI/Crane) at
`63596e33bad94fbb1ca892a02c27069b1941e334`, which adds the Base streaming
and reference-conditioning changes on that upstream parent.

Paths in the first column are relative to this directory. Source paths are
relative to the Crane fork root. Each source hash covers the complete fork
blob, including when the port retained only a slice. Result hashes cover
the exact bytes in this repository after formatting.

| Result path | Result SHA-256 | Source path | Source SHA-256 | Local changes |
| --- | --- | --- | --- | --- |
| `LICENSE` | `fa97a0254263e6bdb08b697553a89f964abf6404453e4dc9b9f51c3af6f173de` | `LICENSE` | `fa97a0254263e6bdb08b697553a89f964abf6404453e4dc9b9f51c3af6f173de` | Byte copy. |
| `float_cast.rs` | `8c3c6138c63afea69b6d45c0ffd8548ff01d3d3dc91eccdfc29670d20d768665` | `crane-core/src/utils/float_cast.rs` | `7617fe57cd62e404b5d306c8c6330ddba0b9bdd2aec3d5d411b29459e8405466` | Retain the single saturating cast used by the encoder. Remove tests and unused casts. |
| `layers/attention.rs` | `4cc6f29868200affda5e17935ca223cd96b6415168d07c41bf774846b4cc0b95` | `crane-core/src/models/modules/attention.rs` | `0071aa54388cb71eeffaeaedc1f4b4c3381a4671cee9e008cbcb76fe74a89ece` | Use Candle linear and RMS norm directly. Keep half-split rotation and F32 CPU and Metal-compatible paths. Remove unrelated test code. |
| `layers/ffn.rs` | `268c67c2349abca559a85d0883a63531f343023e5c45093e30b56a2aad5d86c4` | `crane-core/src/models/modules/ffn.rs` | `a413de3b42306de856296644edff6e5b3944f837152af0d81b33fa667eed491c` | Use Candle linear directly. Keep the ordinary feed-forward path. |
| `layers/flash_attn.rs` | `1153b259dde3e4875b734d4f2739e5f0ddb8c2d6522e54e9f99ec128efd4e6bb` | `crane-core/src/models/modules/flash_attn.rs` | `dfc78cbb5436fac93bbd2c4290650b2b0d9f5633ecb3f6337c4d443f9630ef7d` | Keep F32 CPU dispatch. |
| `layers/kv_cache.rs` | `6b672691e7ed526b72a65a554d5c2a6f35473b0607e8699050f4e13647d74a3e` | `crane-core/src/models/modules/kv_cache.rs` | `ab56f036666cbe2f9aef496237a75509f0e1697a87ca4c74615cf9d53c412554` | Retain the cache implementation and drop upstream tests. |
| `layers/mel.rs` | `045fc86e849d20231f70ad65536157066ba6e7f97f8cdc18155758a9f77b4285` | `crane-core/src/models/modules/mel.rs` | `5dc06c35330a9ecf8bc0bf2443ec224728019733be6878723ffe75c2ad8bc8df` | Retain speaker mel computation and drop upstream tests. |
| `layers/mod.rs` | `de1ef8f52a3ca4cc34785b0b24de6eba962810ef82c8b85018f685bb35033a78` | Local | — | Local module declarations. |
| `layers/rotary.rs` | `6f212c33e85798ef0a0fb53146e56d01e495778c618385cd5ad036cf8ee5d4f9` | `crane-core/src/models/modules/rotary.rs` | `baf491c0f1aa3922921e42f25691f32d0d01dedf03716c0c74543561aba25f51` | Keep rotation and table lookup. Omit unused size getter and upstream tests. |
| `layers/transformer.rs` | `b784e3283ed4339d122000ce4b949abbaa6a53c2c7b45726bec505848be1baab` | `crane-core/src/models/modules/transformer.rs` | `9f82d1e0c9cf391c59a1d07d4f846e57259c2b885f20390e638d60c8ac331988` | Use Candle RMS norm directly. Require the Base rotation tables. |
| `mod.rs` | `65c3025ecbe54927d30b133b94b887f00fc28388c3259265e037f842c2c8aece` | Local | — | Local module declarations and the four sampling settings used by the fork's clone path. |
| `qwen3_tts/config.rs` | `0437822fd768c10d69bbfae5feaac3f342cd3c5de15d0ca906cc9f05df1ce8d6` | `crane-core/src/models/qwen3_tts/config.rs` | `f1d77cda0f0ffa9834d3bb6cbcc9989d8c414d5cc7acdac79b1aca1b78d0cd41` | Drop unused metadata, custom speaker fields and unused rotation configuration. |
| `qwen3_tts/mod.rs` | `0a89533996ab6e235b9ba9cded1e9dcd5257353487ae0b102cb40078102f0f28` | Local | — | Local module declarations. |
| `qwen3_tts/modeling.rs` | `422cab7c22d04c27c2a0010b687bf591f6825c8e6bce432c984a62c882c323e0` | `crane-core/src/models/qwen3_tts/modeling.rs` | `94d25abe1da45215ce462fc6659a8e7c1f1e34c93be4cc5e9c52396c17fce78a` | Keep Base in-context cloning, per-frame generation and frame limits. Require speaker encoder load. Drop other speech modes and ambient ICL override. Keep mask assignment in the existing token order while iterating over slots. |
| `qwen3_tts/speaker.rs` | `b727da712ee3ce52914ebfc5dcd437d0304faf7472f4dadfe63f78662a5e8620` | `crane-core/src/models/qwen3_tts/speaker.rs` | `636d70c27cdbbc2725ff3bf822218b26b6972aa3dc4f7ca37330d31dbd59f8a9` | Box the large encoder block variant and simplify unchanged padding and return operations. |
| `qwen3_tts/speech_tokenizer_v2.rs` | `5c88f6899ecc3656764d247bb9fb8825b5389418936e537bd86533cb93d6020f` | `crane-core/src/models/qwen3_tts/speech_tokenizer_v2.rs` | `756371b6ba91efb2393b06d9879a5b80ed9f512ebd1dbafec6b4206dc4512bf2` | Read the fixed config and bounded safetensors bytes through local file admission. Retain Mimi encoding and block decoding. Drop unused config and diagnostics. Box the large decoder block variant and preserve layer order in the simpler constructors. |
| `qwen3_tts/talker.rs` | `7b962307062e7f4aae96180c5eecce15e8c383c2de0c5a86102eaaadca5f0b16` | `crane-core/src/models/qwen3_tts/talker.rs` | `33831ad9b5638a9675d38471d99285e0f993bb415050ad9c83d3cb65d97de1b2` | Keep the Base prefill, in-context reference conditioning and group-code predictor. Drop named custom voice prefill. Keep the streaming prompt overlay and omit the unused nonstreaming branch. |
| `repeat_kv.rs` | `3559288ef8044bbeb043e33a4ed7a8b2eb0f377186b5fb859833ad78d6063f4a` | `crane-core/src/models/utils.rs` | `411bd3275c8eb4c39328ee50f7e56981f7f2c87244644b310999c71fa403eeb1` | Extract only the grouped KV repeat helper. |
| `../../engine.rs` | `e4fbd9552a11b53254e68c0c5a0af81967596f52a618e7a57db1c9989c533dab` | `crane-core/src/models/qwen3_tts/model.rs` | `bd8c7e6ee58384b764d7fad95e726dbf6d39d7eaf99d87047b7d969778e90c06` | Adapt the Base model load, tokenization and frame-limit entry points to a local F32 driver. |
| `../../engine.rs` | `e4fbd9552a11b53254e68c0c5a0af81967596f52a618e7a57db1c9989c533dab` | `crane-core/src/models/qwen3_tts/model/voice.rs` | `7bd791d29cac8c74ca65df1d7ba1b20778d5525663f375fd1889cbdb9d38ca44` | Adapt reference mel, codec and speaker conditioning. Cache one exact reference. |
| `../../engine.rs` | `e4fbd9552a11b53254e68c0c5a0af81967596f52a618e7a57db1c9989c533dab` | `crane-core/src/models/qwen3_tts/model/stream.rs` | `f39b4ac72d0ddb53c8216ebaf88ffcbfdad1d49023720f19a6ba0c034abf6c45` | Adapt two-frame startup, incremental block decoding and reference trim. Add bounded PCM delivery and request cancellation at the transport boundary. |
| `../../tokenizer.rs` | `d67558287cd743fad9870bd8efb20e80bf6bbcf3569a1d18ddfb6443ced93f61` | `crane-core/src/utils/tokenizer_utils.rs` | `64029e9ee3a2f58b659ddeccf678a06f6bd6dc98a940e6159d1e9361b86c5f84` | Adapt local vocab, merges and special-token handling using pinned bounded bytes. Keep ByteLevel pre-tokenization. |

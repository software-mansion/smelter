# Changelog

## unreleased

### 🐛 Bug fixes

- Fix WHIP and WHEP inputs never ending when the peer disappears without closing the session. Inputs now send EOS after the connection fails (about 30 seconds).
- Fix WHIP input requests hanging after multiple reconnects before queue start or while the input is paused.

## [v0.7.0](https://github.com/software-mansion/smelter/releases/tag/v0.7.0)

### 💥 Breaking changes

- Remove `preset` from `ffmpeg_h264` encoder options. Pass encoder specific options via `ffmpeg_options` instead, e.g. `"ffmpeg_options": { "preset": "ultrafast" }`.
- Remove `send_eos_when` from output options.
- Drop macOS Intel (x86_64) release binaries. Only Apple Silicon builds are published for macOS.

### ✨ New features

- Add MoQ client input and output (`moq_client`). The input has reconnect support. TLS verification can be disabled with `SMELTER_MOQ_DISABLE_TLS_VERIFICATION`.
- Add `encoder_name` option to `ffmpeg_h264` encoder to select which FFmpeg encoder is used.
- Add `ffmpeg_options` to HLS output.
- Add `SMELTER_RENDER_MAX_LAYOUTS_COUNT` environment variable to configure the maximum number of layouts (default 100).
- Support FFmpeg 9.
- Add `start_at_ms` option to MP4 and HLS outputs. Output is created when the register request is handled, but it starts producing data at the specified time.
- Add `buffer` option to RTMP and HLS inputs to control the buffer kept between the live edge and playback, and `ingest_mode` option to RTMP input.
- Return `endpoint_route` when registering a WHEP server output.

### 🐛 Bug fixes

- Fix `VIDEO_INPUT_DELIVERED`/`AUDIO_INPUT_DELIVERED` events not being sent before queue start.
- Handle lost and malformed packets in H264 RTP inputs, and resume decoding on recovery points after packet loss.
- Fix panic on malformed H264 NAL units.
- Fix A/V sync offset caused by AAC and Opus encoder/decoder delays.
- Fix HE-AAC (SBR/PS) decoding and support Opus stereo streams with channel mapping family 1.
- Fix MP4 input looping (dropped first frame, audio/video tracks out of sync between loops).
- Preserve URL query string in RTMP output stream key.
- Return an error when font registration fails.
- Fix image aspect ratio calculations and validate image dimensions.
- Fix side channel on macOS.
- Ensure output EOS and done events are sent when a track ends or a WebRTC connection fails.

### 🔧 Others

- Improve rescaling quality by replacing mip-based Lanczos rescaling with a separable resampler.
- HLS input no longer downloads unused variants.
- Improve audio mixer handling of gaps, clock drift and timestamp discontinuities.
- Update CEF to 158.

## [v0.6.0](https://github.com/software-mansion/smelter/releases/tag/v0.6.0)

### 💥 Breaking changes
- Rename `var<push_constant>` to `var<immediate>` in user-provided shaders ([#1624](https://github.com/software-mansion/smelter/pull/1624) by [@noituri](https://github.com/noituri))
- User-provided shaders now need to include `enable wgpu_binding_array;`. ([#2025](https://github.com/software-mansion/smelter/pull/2025) by [@noituri](https://github.com/noituri))
- Replace `url` field with `stream_key` in RTMP input, port is now defined globally via `SMELTER_RTMP_SERVER_PORT` ([#1656](https://github.com/software-mansion/smelter/pull/1656), [#1677](https://github.com/software-mansion/smelter/pull/1677) by [@wkazmierczak](https://github.com/wkazmierczak))
- Rename `vk-video` feature to `gpu-video` ([#1942](https://github.com/software-mansion/smelter/pull/1942)) by [@jerzywilczek](https://github.com/jerzywilczek)
- Remove `offset_ms` from WHIP and WHEP inputs ([#1974](https://github.com/software-mansion/smelter/pull/1974), [#1857](https://github.com/software-mansion/smelter/pull/1857) by [@wkozyra95](https://github.com/wkozyra95))
- Remove `offset_ms` from RTMP input ([#1656](https://github.com/software-mansion/smelter/pull/1656), [#1677](https://github.com/software-mansion/smelter/pull/1677) by [@wkazmierczak](https://github.com/wkazmierczak))

### ✨ New features
- Add `bitrate` option to software encoders ([#1567](https://github.com/software-mansion/smelter/pull/1567) by [@JBRS307](https://github.com/JBRS307))
- Add `keyframe_interval_ms` option to all encoders ([#1591](https://github.com/software-mansion/smelter/pull/1591) by [@JBRS307](https://github.com/JBRS307))
- Make `framerate` and `resolution` optional for V4L2 input ([#1587](https://github.com/software-mansion/smelter/pull/1587) by [@jerzywilczek](https://github.com/jerzywilczek))
- Support BGRA and ARGB textures in DeckLink input ([#1607](https://github.com/software-mansion/smelter/pull/1607), [#1608](https://github.com/software-mansion/smelter/pull/1608), [#1614](https://github.com/software-mansion/smelter/pull/1614) by [@wkozyra95](https://github.com/wkozyra95))
- Add options to all WebRTC inputs/outputs to manage ICE candidates ([#1727](https://github.com/software-mansion/smelter/pull/1727), [#1734](https://github.com/software-mansion/smelter/pull/1734) by [@wkozyra95](https://github.com/wkozyra95))
  - `SMELTER_WEBRTC_UDP_PORT_RANGE`
  - `SMELTER_WEBRTC_UDP_MUX_PORT`
  - `SMELTER_WEBRTC_1_TO_1_NAT_IPS`
- Add pause support for inputs ([#1798](https://github.com/software-mansion/smelter/pull/1798), [#1843](https://github.com/software-mansion/smelter/pull/1843) by [@wkozyra95](https://github.com/wkozyra95))
- Add seek support for MP4 input ([#1817](https://github.com/software-mansion/smelter/pull/1817), [#1830](https://github.com/software-mansion/smelter/pull/1830) by [@wkozyra95](https://github.com/wkozyra95))
- Add `/input/:id/update` endpoint for pause and seek operations ([#1798](https://github.com/software-mansion/smelter/pull/1798), [#1817](https://github.com/software-mansion/smelter/pull/1817) by [@wkozyra95](https://github.com/wkozyra95))
- Add `side_channel` option to all inputs for sharing input data with external processes ([#1899](https://github.com/software-mansion/smelter/pull/1899) by [@wkozyra95](https://github.com/wkozyra95))
- Add `buffer_size_ms` option to RTP, WHIP, and WHEP inputs to configure jitter buffer size ([#1974](https://github.com/software-mansion/smelter/pull/1974) by [@wkozyra95](https://github.com/wkozyra95))
- Add `AUDIO_INPUT_PAUSED` and `VIDEO_INPUT_PAUSED` WebSocket events ([#1843](https://github.com/software-mansion/smelter/pull/1843) by [@wkozyra95](https://github.com/wkozyra95))
- Add `OUTPUT_ERROR` WebSocket event when output/input fails after initialization ([#1753](https://github.com/software-mansion/smelter/pull/1753) by [@wkozyra95](https://github.com/wkozyra95))
- RTMPS support for RTMP input ([#1777](https://github.com/software-mansion/smelter/pull/1777), [#1677](https://github.com/software-mansion/smelter/pull/1677) by [@wkazmierczak](https://github.com/wkazmierczak))

### 🐛 Bug fixes

- Fix audio artifacts on WebRTC jitter-buffer changes ([#1639](https://github.com/software-mansion/smelter/pull/1639) by [@wkozyra95](https://github.com/wkozyra95))

### 🔧 Others

- Add OpenAPI specification ([#1692](https://github.com/software-mansion/smelter/pull/1692), [#1703](https://github.com/software-mansion/smelter/pull/1703) by [@JBRS307](https://github.com/JBRS307))
- Support FFmpeg 8.1 ([#1833](https://github.com/software-mansion/smelter/pull/1833) by [@JBRS307](https://github.com/JBRS307))
- Replace FFmpeg-based RTMP server implementation. ([#1656](https://github.com/software-mansion/smelter/pull/1656), [#1677](https://github.com/software-mansion/smelter/pull/1677) by [@wkazmierczak](https://github.com/wkazmierczak))

## [v0.5.0](https://github.com/software-mansion/smelter/releases/tag/v0.5.0)

### 💥 Breaking changes
- Rename decoder `vulkan_video` to `vulkan_h264`. ([#1032](https://github.com/software-mansion/live-compositor/pull/1032) by [@wkozyra95](https://github.com/wkozyra95))
- Replace `video_decoder` with codec specific `decoder_map` option in MP4 input. ([#1032](https://github.com/software-mansion/live-compositor/pull/1032) by [@wkozyra95](https://github.com/wkozyra95))
- Remove `audio` field in WHIP input ([#997](https://github.com/software-mansion/smelter/pull/997) by [@wkazmierczak](https://github.com/wkazmierczak))
- Remove `decoder`/`encoder` options in WHIP input/output with `decoder_preferences`/`encoder_preferences`. ([#1061](https://github.com/software-mansion/smelter/pull/1061), [#1084](https://github.com/software-mansion/smelter/pull/1084) by [@wkazmierczak](https://github.com/wkazmierczak))
- Move `channels` field from `encoder` to `audio` options. ([#1067](https://github.com/software-mansion/smelter/pull/1067) by [@wkazmierczak](https://github.com/wkazmierczak))
- Remove `forward_error_correction` option for OPUS in RTP and WHIP inputs. ([#1156](https://github.com/software-mansion/smelter/pull/1156) by [@JBRS307](https://github.com/JBRS307))
- Rename `whip` input name to `whip_server` and `whip` output name with `whip_client`. ([#1245](https://github.com/software-mansion/smelter/pull/1245) by [@wkazmierczak](https://github.com/wkazmierczak))

### ✨ New features

- Add RTMP client output. ([#1051](https://github.com/software-mansion/live-compositor/pull/1051) by [@WojciechBarczynski](https://github.com/WojciechBarczynski), [@wkozyra95](https://github.com/wkozyra95))
- Add support for VP8 and VP9 codecs. ([#988](https://github.com/software-mansion/smelter/pull/988), [#1040](https://github.com/software-mansion/smelter/pull/1040), [#1043](https://github.com/software-mansion/smelter/pull/1043), [#1093](https://github.com/software-mansion/smelter/pull/1093) by [@wkazmierczak](https://github.com/wkazmierczak))
- Add decoder/encoder preferences on WHIP input/output ([#997](https://github.com/software-mansion/smelter/pull/997), [#1061](https://github.com/software-mansion/smelter/pull/1061), [#1070](https://github.com/software-mansion/smelter/pull/1070), [#1084](https://github.com/software-mansion/smelter/pull/1084) by [@wkazmierczak](https://github.com/wkazmierczak))
- Add `forward_error_correction` option for Opus encoder in RTP and WHIP outputs ([#1159](https://github.com/software-mansion/smelter/pull/1159), [#1176](https://github.com/software-mansion/smelter/pull/1176) by [@JBRS307](https://github.com/JBRS307))
- Add HLS input. ([#1158](https://github.com/software-mansion/smelter/pull/1158) by [@noituri](https://github.com/noituri))
- Add HLS output. ([#1167](https://github.com/software-mansion/smelter/pull/1167) by [@noituri](https://github.com/noituri))
- Add WHEP server output. ([#1196](https://github.com/software-mansion/smelter/pull/1196) by [@wkazmierczak](https://github.com/wkazmierczak))
- Add support for Vulkan-based H264 encoder (via `vk-video`). ([#1244](https://github.com/software-mansion/smelter/pull/1244) by [@noituri](https://github.com/noituri))
- Add WHEP client input. ([#1376](https://github.com/software-mansion/smelter/pull/1376) by [@wkazmierczak](https://github.com/wkazmierczak))
- Add jitter buffer to RTP, WHIP and WHEP inputs ([#1489](https://github.com/software-mansion/smelter/pull/1489) by [@wkozyra95](https://github.com/wkozyra95))
- Add experimental support for RTMP server input. ([#1525](https://github.com/software-mansion/smelter/pull/1525) by [@wkazmierczak](https://github.com/wkazmierczak))
- Add experimental support for V4L2 API. ([#1560](https://github.com/software-mansion/smelter/pull/1560) by [@jerzywilczek](https://github.com/jerzywilczek))


### 🐛 Bug fixes

- Fix web renderer crashing when multiple Smelter instances are run. ([#1016](https://github.com/software-mansion/smelter/pull/1016) by [@noituri](https://github.com/noituri))
- Fix web renderer's `chromium_embedding`. ([#1033](https://github.com/software-mansion/smelter/pull/1033) by [@noituri](https://github.com/noituri))
- Fix memory leaks in web renderer. ([#1068](https://github.com/software-mansion/smelter/pull/1068) by [@noituri](https://github.com/noituri))

## [v0.4.2](https://github.com/software-mansion/live-compositor/releases/tag/v0.4.2)

### 🐛 Bug fixes (backported)

- Fix web renderer crashing when multiple Smelter instances are run. ([#1016](https://github.com/software-mansion/smelter/pull/1016) by [@noituri](https://github.com/noituri))
- Fix web renderer's `chromium_embedding`. ([#1033](https://github.com/software-mansion/smelter/pull/1033) by [@noituri](https://github.com/noituri))

## [v0.4.1](https://github.com/software-mansion/live-compositor/releases/tag/v0.4.1)

### 🐛 Bug fixes

- Fix DeckLink color tint (green tint on output). ([#1000](https://github.com/software-mansion/live-compositor/pull/1000) by [@wkozyra95](https://github.com/wkozyra95))
- Fix AAC codec information in MP4 output. ([#998](https://github.com/software-mansion/live-compositor/pull/998), [#999](https://github.com/software-mansion/live-compositor/pull/999) by [@wkozyra95](https://github.com/wkozyra95))

## [v0.4.0](https://github.com/software-mansion/live-compositor/releases/tag/v0.4.0)

### 💥 Breaking changes

- Drop support for `SHADER_UNUSED_VERTEX_OUTPUT` `wgpu` feature.  ([#733](https://github.com/software-mansion/live-compositor/pull/733) by [@jerzywilczek](https://github.com/jerzywilczek))
- Rename component properties describing color. Remove `_rgba` suffix. ([#896](https://github.com/software-mansion/live-compositor/issues/896) by [@BrtqKr](https://github.com/BrtqKr))
- Replace the `LIVE_COMPOSITOR_OUTPUT_SAMPLE_RATE` configuration environment variable with `LIVE_COMPOSITOR_MIXING_SAMPLE_RATE`. The output sample rate is now determined using encoder options on `register_output`. Change the default output sample rate for AAC codec to 44100 Hz. ([#925](https://github.com/software-mansion/live-compositor/pull/925) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Change prefix of all environment variables `LIVE_COMPOSITOR_` → `SMELTER_`. ([#941](https://github.com/software-mansion/live-compositor/pull/941) by [@wkozyra95](https://github.com/wkozyra95))

### ✨ New features

- Add `loop` option for MP4 input. ([#699](https://github.com/software-mansion/live-compositor/pull/699) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Add `LIVE_COMPOSITOR_LOG_FILE` environment variable to enable logging to file ([#853](https://github.com/software-mansion/live-compositor/pull/853) by [@wkozyra95](https://github.com/wkozyra95))
- Add border, border radius and box shadow options to `Rescaler` and `View` components. ([#815](https://github.com/software-mansion/live-compositor/pull/815) by [@WojciechBarczynski](https://github.com/WojciechBarczynski)), ([#839](https://github.com/software-mansion/live-compositor/pull/839), [#842](https://github.com/software-mansion/live-compositor/pull/842), [#858](https://github.com/software-mansion/live-compositor/pull/858) by [@wkozyra95](https://github.com/wkozyra95))
- Extend supported color formats. ([#896](https://github.com/software-mansion/live-compositor/issues/896) by [@BrtqKr](https://github.com/BrtqKr))
- Allow specifying output sample rates per output in `register_output` requests. ([#925](https://github.com/software-mansion/live-compositor/pull/925) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Add WHIP server as an input. ([#881](https://github.com/software-mansion/live-compositor/pull/881) by [@wkazmierczak](https://github.com/wkazmierczak))
- Add WHIP client as an output. ([#834](https://github.com/software-mansion/live-compositor/pull/834) by [@wkazmierczak](https://github.com/wkazmierczak), [@brzep](https://github.com/brzep))
- Add Vulkan based hardware decoder. ([#803](https://github.com/software-mansion/live-compositor/pull/803), [#875](https://github.com/software-mansion/live-compositor/pull/875) by [@jerzywilczek](https://github.com/jerzywilczek))
- Add padding options to `View` component. ([#931](https://github.com/software-mansion/live-compositor/pull/931) by [@noituri](https://github.com/noituri))

### 🐛 Bug fixes

- Fix AAC output unregister before the first sample. ([#714](https://github.com/software-mansion/live-compositor/pull/714) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Fix output mp4 timestamps when output is registered after pipeline start. ([#731](https://github.com/software-mansion/live-compositor/pull/731) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))

### 🔧 Others

- Automatically rename file under the output path for MP4 output if it already exists. ([#684](https://github.com/software-mansion/live-compositor/pull/684) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Make `video.encoder.preset` optional in the output register. ([#782](https://github.com/software-mansion/live-compositor/pull/782) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Use FFmpeg option `-movflags faststart` when creating **\*.mp4** files. ([#807](https://github.com/software-mansion/live-compositor/pull/807) by [@jerzywilczek](https://github.com/jerzywilczek))
- Return **\*.mp4** duration when registering inputs. ([#890](https://github.com/software-mansion/live-compositor/pull/890) by [@wkozyra95](https://github.com/wkozyra95))

## [v0.3.0](https://github.com/software-mansion/live-compositor/releases/tag/v0.3.0)

### 💥 Breaking changes

- Remove `forward_error_correction` option from RTP OPUS output. ([#615](https://github.com/software-mansion/live-compositor/pull/615) by [@wkozyra95](https://github.com/wkozyra95))

### ✨ New features

- Support DeckLink cards as an input. ([#587](https://github.com/software-mansion/live-compositor/pull/587), [#597](https://github.com/software-mansion/live-compositor/pull/597), [#598](https://github.com/software-mansion/live-compositor/pull/598), [#599](https://github.com/software-mansion/live-compositor/pull/599) by [@wkozyra95](https://github.com/wkozyra95))
- Add `LIVE_COMPOSITOR_INPUT_BUFFER_DURATION_MS` environment variable to control input stream buffer size. ([#600](https://github.com/software-mansion/live-compositor/pull/600) by [@wkozyra95](https://github.com/wkozyra95))
- Add endpoint for requesting keyframe on the output stream. ([#620](https://github.com/software-mansion/live-compositor/pull/620) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Add MP4 output ([#657](https://github.com/software-mansion/live-compositor/pull/657) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))
- Add `OUTPUT_DONE` WebSocket event ([#658](https://github.com/software-mansion/live-compositor/pull/658) by [@WojciechBarczynski](https://github.com/WojciechBarczynski))

### 🐛 Bug fixes

- Fix input queueing when some of the inputs do not produce frames/samples . ([#625](https://github.com/software-mansion/live-compositor/pull/625) by [@wkozyra95](https://github.com/wkozyra95))

## [v0.2.0](https://github.com/software-mansion/live-compositor/releases/tag/v0.2.0)

Initial release

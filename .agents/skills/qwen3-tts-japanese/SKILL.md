---
name: qwen3-tts-japanese
description: Generate Japanese speech audio using Qwen3-TTS model running on a remote GPU server (mulan@100.120.8.32). Use when the user wants to hear Japanese text read aloud, needs text-to-speech (TTS) for Japanese language learning, or requests audio pronunciation of Japanese words, phrases, or sentences. Also use when the user asks to "read this in Japanese," "say this in Japanese," or "pronounce this Japanese text."
---

# Qwen3-TTS Japanese

Generate Japanese speech audio via a remote Qwen3-TTS model on a GPU server.

## Prerequisites

- SSH key-based access to `mulan@100.120.8.32` (no password required)
- The remote server has Qwen3-TTS 1.7B model pre-installed at `~/ai-models/qwen3-tts/`

## Quick Usage

### Option 1: Run the bundled script

```bash
python3 .agents/skills/qwen3-tts-japanese/scripts/generate_japanese_tts.py "こんにちは"
```

Specify custom output path:

```bash
python3 .agents/skills/qwen3-tts-japanese/scripts/generate_japanese_tts.py "おはようございます" -o ~/Desktop/ohayou.wav
```

### Option 2: Manual steps

1. SSH to the remote server and activate the virtual environment:
   ```bash
   ssh mulan@100.120.8.32
   source ~/ai-models/qwen3-tts/venv/bin/activate
   ```

2. Use the Python inference script at `~/ai-models/qwen3-tts/test_qwen3_tts.py` as a reference.

3. For Japanese voice clone, use `generate_voice_clone` with:
   - `language="Japanese"`
   - `ref_audio` pointing to the local reference audio file
   - `local_files_only=True` (server has no external internet)

4. The model path is `~/ai-models/qwen3-tts/models/Qwen3-TTS-12Hz-1.7B-Base`.

5. Download the generated WAV file via `scp`.

## Important Notes

- **Language**: Always set `language="Japanese"` for Japanese text.
- **Offline mode**: The server cannot reach HuggingFace. Set `HF_HUB_OFFLINE=1` and `local_files_only=True`.
- **Inference method**: Use `generate_voice_clone` with the 1.7B model. The 0.6B model does not support voice design.
- **Reference audio**: Use `/home/mulan/ai-models/indextts/venv/lib/python3.12/site-packages/gradio/test_data/test_audio.wav` as the default reference.
- **Quality**: Qwen3-TTS is primarily trained on Chinese. Japanese pronunciation may have a slight accent. Recommend this as a reference tool, not a native speaker replacement.

#!/usr/bin/env python3
"""Generate Japanese speech using Qwen3-TTS on a remote GPU server."""

import argparse
import subprocess
import sys

REMOTE_HOST = "mulan@100.120.8.32"
REMOTE_VENV = "/home/mulan/ai-models/qwen3-tts/venv/bin/activate"
REMOTE_MODEL = "/home/mulan/ai-models/qwen3-tts/models/Qwen3-TTS-12Hz-1.7B-Base"
REMOTE_REF_AUDIO = (
    "/home/mulan/ai-models/indextts/venv/lib/python3.12/site-packages/"
    "gradio/test_data/test_audio.wav"
)


def generate(text: str, output_local: str) -> None:
    """Generate TTS audio for Japanese text and download it locally."""
    remote_script = "/tmp/gen_jp_tts.py"
    remote_output = "/tmp/qwen_jp_output.wav"

    script_content = f'''import sys
sys.path.insert(0, "/home/mulan/ai-models/qwen3-tts")
import os
os.environ["HF_HUB_OFFLINE"] = "1"
import torch
import soundfile as sf
from qwen_tts import Qwen3TTSModel

model = Qwen3TTSModel.from_pretrained(
    "{REMOTE_MODEL}",
    device_map="cuda:0",
    dtype=torch.bfloat16,
    local_files_only=True,
)

text = {repr(text)}
wavs, sr = model.generate_voice_clone(
    text=text,
    language="Japanese",
    ref_audio="{REMOTE_REF_AUDIO}",
    x_vector_only_mode=True,
    non_streaming_mode=True,
)

sf.write("{remote_output}", wavs[0], sr)
print("{remote_output}")
'''

    # Write script to remote server
    ssh_write = [
        "ssh", "-o", "StrictHostKeyChecking=no",
        REMOTE_HOST, f"cat > {remote_script}"
    ]
    subprocess.run(ssh_write, input=script_content.encode(), check=True)

    # Run generation
    ssh_run = [
        "ssh", "-o", "StrictHostKeyChecking=no",
        REMOTE_HOST,
        f"source {REMOTE_VENV} && python3 {remote_script}"
    ]
    result = subprocess.run(ssh_run, capture_output=True, text=True)
    if result.returncode != 0:
        print("TTS generation failed:", file=sys.stderr)
        print(result.stderr, file=sys.stderr)
        sys.exit(1)

    # Download audio file
    subprocess.run([
        "scp", "-o", "StrictHostKeyChecking=no",
        f"{REMOTE_HOST}:{remote_output}", output_local
    ], check=True)

    # Cleanup remote temp files
    subprocess.run([
        "ssh", "-o", "StrictHostKeyChecking=no",
        REMOTE_HOST, f"rm -f {remote_script} {remote_output}"
    ], check=False)

    print(f"Saved to: {output_local}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description="Generate Japanese TTS audio via remote Qwen3-TTS."
    )
    parser.add_argument("text", help="Japanese text to synthesize")
    parser.add_argument(
        "-o", "--output",
        default="/tmp/qwen_japanese_output.wav",
        help="Local output path for the WAV file (default: /tmp/qwen_japanese_output.wav)"
    )
    args = parser.parse_args()
    generate(args.text, args.output)

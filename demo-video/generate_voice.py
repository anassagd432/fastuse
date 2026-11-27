"""Generate Charlie / Eleven v4 narration with alignment. Never stores API keys.
Reuses an identical local take; pass --force to request a new generation.
"""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parent
OUTPUT = ROOT / 'public' / 'audio' / 'narration'
VOICE_ID = 'IKne3meq5aSn9XLyUdCD'
MODEL = 'eleven_v4'
BEATS = [
 {'id':'hook','start':0.10,'end':3.38,'text':'You give AI a task. It takes your mouse.'},
 {'id':'proof','start':3.62,'end':9.35,'text':'Meet Fastuse. Describe what you need. Your assistant handles the clicks, while you keep creating.'},
 {'id':'browser','start':9.62,'end':14.85,'text':'Your own browser, already signed in. One request. Every step handled.'},
 {'id':'numbers','start':15.10,'end':20.38,'text':'Less waiting between actions. More time for your ideas. You stay in control.'},
 {'id':'cta','start':20.60,'end':24.80,'text':'Ask your assistant to help install Fastuse. Build with AI.'},
]

def load_key():
    if os.environ.get('ELEVENLABS_API_KEY'):
        return os.environ['ELEVENLABS_API_KEY']
    # Existing account configuration used by this project's original generator.
    config = Path.home() / 'AppData' / 'Local' / 'hermes' / '.env'
    if config.is_file():
        for line in config.read_text(encoding='utf-8-sig').splitlines():
            name, sep, value = line.strip().partition('=')
            if sep and name.strip() == 'ELEVENLABS_API_KEY':
                return value.strip().strip(chr(34)).strip(chr(39))
    raise SystemExit('Set ELEVENLABS_API_KEY or restore the existing local account configuration.')

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--force', action='store_true')
    args = parser.parse_args()
    text = '\n\n'.join(b['text'] for b in BEATS)
    payload = {'text':text, 'model_id':MODEL, 'voice_settings':{
        'stability':0.5, 'similarity_boost':0.8, 'style':0.15,
        'use_speaker_boost':True}, 'seed':20261112}
    fingerprint = hashlib.sha256(json.dumps(payload,sort_keys=True).encode()).hexdigest()
    OUTPUT.mkdir(parents=True,exist_ok=True)
    manifest = OUTPUT / 'generation.json'
    audio = OUTPUT / 'charlie_v4_raw.mp3'
    if not args.force and manifest.is_file() and audio.is_file():
        previous=json.loads(manifest.read_text())
        if previous.get('fingerprint') == fingerprint:
            print('Reusing matching ElevenLabs narration; no API credits used.'); return
    req = urllib.request.Request(
        'https://api.elevenlabs.io/v1/text-to-speech/'+VOICE_ID+'/with-timestamps?output_format=mp3_44100_128',
        data=json.dumps(payload).encode(),
        headers={'xi-api-key':load_key(),'Content-Type':'application/json'}, method='POST')
    try:
        with urllib.request.urlopen(req,timeout=180) as response:
            data=json.load(response)
    except urllib.error.HTTPError as e:
        detail=json.loads(e.read()).get('detail',{})
        raise SystemExit(f"ElevenLabs HTTP {e.code}: {detail.get('status','generation failed')}") from None
    audio.write_bytes(base64.b64decode(data.pop('audio_base64')))
    data.update({'provider':'ElevenLabs','voice_name':'Charlie','voice_id':VOICE_ID,
        'model':MODEL,'script':text,'beats':BEATS,'fingerprint':fingerprint})
    manifest.write_text(json.dumps(data,indent=2)+'\n')
    (ROOT/'narration-script.txt').write_text('\n\n'.join(
        f"{b['start']:.2f}-{b['end']:.2f}s: {b['text']}" for b in BEATS)+'\n')
    print(f'Saved ElevenLabs {MODEL} / Charlie: {len(text)} characters, {len(text.split())} words.')

if __name__ == '__main__':
    main()

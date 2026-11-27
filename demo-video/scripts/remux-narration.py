"""Replace audio in both existing masters without re-encoding their video."""
import json
from pathlib import Path
import shutil
import subprocess

ROOT = Path(__file__).resolve().parents[1]
report = []
for name, width, height in [('fastuse_reel', 1080, 1920), ('fastuse_landscape', 1920, 1080)]:
    master = ROOT / 'out' / (name + '.mp4')
    narrated = ROOT / 'out' / (name + '_narrated.mp4')
    backup = ROOT / 'out' / (name + '_music_only.mp4')
    if not master.exists():
        raise SystemExit(f'Render {master.name} with npm run build first.')
    if not backup.exists():
        shutil.copy2(master, backup)
    subprocess.run(['ffmpeg', '-v', 'error', '-y', '-i', str(master),
        '-i', str(ROOT / 'public' / 'audio' / 'launch_mix.wav'),
        '-map', '0:v:0', '-map', '1:a:0', '-c:v', 'copy',
        '-c:a', 'aac', '-b:a', '320k', '-t', '25', '-movflags', '+faststart',
        '-metadata', 'comment=ElevenLabs Charlie / Eleven v4 narration; no added SFX',
        str(narrated)], check=True)
    meta = json.loads(subprocess.check_output(['ffprobe', '-v', 'error',
        '-show_streams', '-show_format', '-of', 'json', str(narrated)]))
    v = next(s for s in meta['streams'] if s['codec_type'] == 'video')
    a = next(s for s in meta['streams'] if s['codec_type'] == 'audio')
    assert (v['width'], v['height'], v['r_frame_rate'], v['nb_frames']) == (width, height, '60/1', '1500')
    assert v['color_space'] == 'bt709' and a['codec_name'] == 'aac' and a['channels'] == 2
    assert abs(float(v['duration']) - 25) < .001
    subprocess.run(['ffmpeg', '-v', 'error', '-xerror', '-i', str(narrated), '-f', 'null', '-'],
        stdout=subprocess.DEVNULL, check=True)
    # Compare decoded video hashes to prove the picture survived unchanged.
    def picture_hash(p):
        return subprocess.check_output(['ffmpeg', '-v', 'error', '-i', str(p),
            '-map', '0:v:0', '-f', 'hash', '-hash', 'sha256', '-'], text=True).strip()
    assert picture_hash(master) == picture_hash(narrated)
    shutil.copy2(narrated, master)
    result = {'file': narrated.name, 'primary': master.name, 'width': width, 'height': height,
        'fps': 60, 'frames': 1500, 'videoDuration': 25, 'audio': 'AAC stereo 48kHz',
        'voice': 'ElevenLabs Charlie / eleven_v4', 'pictureUnchanged': True, 'fullDecode': 'pass'}
    report.append(result)
    print(json.dumps(result))
(ROOT / 'out' / 'narration-verification.json').write_text(json.dumps(report, indent=2) + '\n')

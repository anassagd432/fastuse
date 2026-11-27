"""Fit ElevenLabs narration to the five beats and mix a quiet music bed.
No added click, whoosh, typing, or transition sound effects are used.
Requires ffmpeg; uses only Python's standard library. Run generate_voice.py first.
"""
from array import array
import json
import math
from pathlib import Path
import subprocess
import wave

ROOT = Path(__file__).resolve().parent
AUDIO = ROOT / 'public' / 'audio'
WORK = ROOT / 'out' / 'audio-work'
SR = 48000
SAMPLES = SR * 25
WORK.mkdir(parents=True, exist_ok=True)

def ffmpeg(args, data=None):
    return subprocess.run(['ffmpeg','-hide_banner','-loglevel','error','-y',*args],
        input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True).stdout

def decode(path, channels=1, extra=None):
    return array('h', ffmpeg([*(extra or []),'-i',str(path),'-ar',str(SR),
        '-ac',str(channels),'-f','s16le','-']))

def save_wav(path, values, channels=1):
    with wave.open(str(path),'wb') as f:
        f.setnchannels(channels); f.setsampwidth(2); f.setframerate(SR)
        f.writeframes(values.tobytes())

manifest_path = AUDIO / 'narration' / 'generation.json'
if not manifest_path.exists():
    raise SystemExit('Run npm run voice to generate the synced ElevenLabs narration first.')
manifest = json.loads(manifest_path.read_text())
align = manifest.get('normalized_alignment') or manifest['alignment']
text = ''.join(align['characters'])
raw = decode(AUDIO / 'narration' / 'charlie_v4_raw.mp3')
voice = array('h', [0]) * SAMPLES
report = []
cursor = 0
for beat in manifest['beats']:
    i = text.index(beat['text'],cursor)
    j = i + len(beat['text']) - 1
    cursor = j + 1
    start = max(0,int((align['character_start_times_seconds'][i]-.05)*SR))
    end = min(len(raw),int((align['character_end_times_seconds'][j]+.10)*SR))
    segment = raw[start:end]
    # Trim only near-silent lead/tail, retaining 40ms around the detected voice.
    block = 480
    chunks = [segment[k:k+block] for k in range(0,len(segment),block)]
    active = [math.sqrt(sum((s/32768)**2 for s in c)/len(c))>.003 for c in chunks]
    voiced = [k for k,v in enumerate(active) if v]
    if not voiced:
        raise RuntimeError('Silent TTS beat: '+beat['id'])
    lo,hi=max(0,voiced[0]-4),min(len(chunks),voiced[-1]+5)
    chunks,active = chunks[lo:hi],active[lo:hi]
    result = array('h')
    k=0; removed=0
    while k<len(chunks):
        if active[k]:
            result.extend(chunks[k]); k+=1; continue
        last=k
        while last<len(chunks) and not active[last]: last+=1
        count=last-k
        # Retain 160ms of each pause; never cut through audible speech.
        indices = list(range(k,last)) if count<18 else list(range(k,k+8))+list(range(last-8,last))
        removed += max(0,count-len(indices))*block
        for index in indices: result.extend(chunks[index])
        k=last
    available=beat['end']-beat['start']-.015
    speed=max(1,len(result)/SR/available)
    if speed>1.15:
        raise RuntimeError(f"Rewrite {beat['id']}: needs {speed:.3f}x tempo (maximum 1.15).")
    if speed>1.001:
        result=array('h',ffmpeg(['-f','s16le','-ar',str(SR),'-ac','1','-i','-',
            '-af',f'atempo={speed:.8f}','-f','s16le','-'],result.tobytes()))
    # Tiny edge fades prevent edits from clicking; no pitch or EQ effects here.
    fade=int(.004*SR)
    for k in range(min(fade,len(result)//2)):
        result[k]=int(result[k]*k/fade)
        result[-k-1]=int(result[-k-1]*k/fade)
    offset=round(beat['start']*SR)
    if offset+len(result)>round(beat['end']*SR)+480:
        raise RuntimeError('Narration extends beyond its beat')
    voice[offset:offset+len(result)]=result
    report.append({'id':beat['id'],'text':beat['text'],'start':beat['start'],
        'end':round((offset+len(result))/SR,4),'pitchPreservingTempo':round(speed,5),
        'quietPauseRemovedSeconds':round(removed/SR,3)})

save_wav(WORK/'voice_unmastered.wav',voice)
ffmpeg(['-i',str(WORK/'voice_unmastered.wav'),'-af',
    'highpass=f=70,lowpass=f=14000,loudnorm=I=-16:TP=-2:LRA=7',
    '-ar',str(SR),'-ac','1',str(AUDIO/'voiceover.wav')])
ffmpeg(['-i',str(AUDIO/'voiceover.wav'),'-c:a','libmp3lame','-b:a','192k',
    '-metadata','artist=ElevenLabs Charlie',str(AUDIO/'voiceover.mp3')])

# Use the original supplied music, never the former mix containing added SFX.
music=array('h',ffmpeg(['-ss','7.68','-i',str(AUDIO/'cyber_beat.wav'),'-t','25',
    '-af','highpass=f=45,lowpass=f=4500,volume=0.18',
    '-ar',str(SR),'-ac','2','-f','s16le','-']))
master_voice=decode(AUDIO/'voiceover.wav')
mixed=[]; gain=1.0
for offset in range(0,SAMPLES,480):
    v=master_voice[offset:offset+480]
    rms=math.sqrt(sum((s/32768)**2 for s in v)/max(1,len(v)))
    target=.40 if rms>.008 else 1.0
    smoothing=.42 if target<gain else .96
    previous=gain; gain=smoothing*gain+(1-smoothing)*target
    for j,speech in enumerate(v):
        t=(offset+j)/SR
        envelope=min(1,t/.012,max(0,(25-t)/.25))
        g=previous+(gain-previous)*j/480
        for channel in (0,1):
            m=music[(offset+j)*2+channel]/32768 if (offset+j)*2+channel<len(music) else 0
            mixed.append((speech/32768*.96+m*g)*envelope)
peak=max(abs(v) for v in mixed)
scale=min(1,.89125/max(peak,.001))
output=array('h',(int(max(-.999,min(.999,s*scale))*32767) for s in mixed))
save_wav(AUDIO/'launch_mix.wav',output,2)
(AUDIO/'narration'/'timing.json').write_text(json.dumps({
    'provider':'ElevenLabs','voice':'Charlie','model':'eleven_v4',
    'duration':25,'sampleRate':SR,'addedSoundEffects':False,'beats':report},indent=2)+'\n')
print(json.dumps(report,indent=2))
print('25s mix: ElevenLabs narration, speech-ducked music, no added sound effects.')

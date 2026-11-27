import React from 'react';
import {interpolate} from 'remotion';
import {T} from '../theme';

const clamp = {extrapolateLeft: 'clamp', extrapolateRight: 'clamp'} as const;
const line: React.CSSProperties = {display: 'flex', alignItems: 'center'};
export const Controls: React.FC = () => <div style={{...line, gap: 32, marginLeft: 'auto', color: '#B8BBC3', fontSize: 21}}><span>−</span><span>□</span><span>×</span></div>;

export const Pointer: React.FC<{x: number; y: number; color?: string; click?: number; label?: string}> = ({x, y, color = '#FFF', click = -100, label}) => {
  const p = Math.max(0, Math.min(1, click / 18));
  return <div style={{position: 'absolute', left: x, top: y, zIndex: 8, filter: color === T.blue ? 'drop-shadow(0 0 9px #448aff88)' : 'drop-shadow(0 2px 2px #000)'}}>
    {click >= 0 && click < 18 && <div style={{position: 'absolute', width: 70 * p, height: 70 * p, left: -35 * p, top: -35 * p, borderRadius: '50%', border: `2px solid ${color}`, opacity: 1 - p}}/>}
    <svg width="36" height="44" viewBox="0 0 28 34"><path d="M2 2L3 28L10 21L16 32L21 29L15 19L26 18Z" fill={color} stroke={color === '#FFF' ? '#16181C' : '#DAE8FF'} strokeWidth="1.5" strokeLinejoin="round"/></svg>
    {label && <div style={{position: 'absolute', top: 38, left: 23, whiteSpace: 'nowrap', background: '#1B345D', borderRadius: 5, padding: '5px 12px', fontSize: 21, color: '#D8E7FF'}}>{label}</div>}
  </div>;
};

export const Aura: React.FC = () => <>
  <div style={{position: 'absolute', inset: 0, border: `2px solid ${T.blue}`, borderRadius: 13, boxShadow: 'inset 0 0 28px #448aff28', pointerEvents: 'none', zIndex: 6}}/>
  <div style={{position: 'absolute', top: 11, left: '50%', translate: '-50% 0', background: '#15213A', border: '1px solid #448aff70', borderRadius: 99, padding: '7px 19px', fontSize: 24, color: '#DCE9FF', zIndex: 7, whiteSpace: 'nowrap'}}>● Controlled by fastuse</div>
</>;

export const Window: React.FC<{children: React.ReactNode; title: string; icon?: string; height: number; aura?: boolean; style?: React.CSSProperties}> = ({children, title, icon = '▣', height, aura, style}) => <div style={{height, background: '#1F1F1F', border: `1px solid ${T.border}`, borderRadius: 13, boxShadow: '0 22px 60px #0005', overflow: 'hidden', position: 'relative', flexShrink: 0, ...style}}>
  <div style={{...line, height: 56, padding: '0 20px', gap: 14, background: '#202020', fontSize: 24, color: '#CECFD3'}}><span style={{color: '#6BB4F3'}}>{icon}</span><span>{title}</span><Controls/></div>
  {children}{aura && <Aura/>}
</div>;

const syntax = (s: string) => s.split(/(\/\/.*$|"[^"]*"|\b(?:export|async|function|const|await|return|true)\b|\b(?:Promise|string|void)\b)/g).map((t, i) => <span key={i} style={{color: t.startsWith('//') ? '#81A472' : t.startsWith('"') ? '#CE9178' : /^(export|async|function|const|await|return|true)$/.test(t) ? '#C586C0' : /^(Promise|string|void)$/.test(t) ? '#4EC9B0' : '#D4D4D4'}}>{t}</span>);
export const Editor: React.FC<{frame: number; height?: number; hijack?: boolean; compact?: boolean}> = ({frame, height = 420, hijack, compact}) => {
  const code = '  const result = await runTask();\n  return result;\n}';
  const n = Math.floor(interpolate(hijack ? Math.min(frame, 28) : frame, [0, hijack ? 100 : 345], [0, code.length], clamp));
  const lines = ['export async function ship() {', ...code.slice(0, n).split('\n')];
  const visibleLines = compact ? lines.slice(-2) : lines;
  const jump = hijack && frame >= 30;
  const x = jump ? interpolate(frame, [30, 36, 60, 66, 125, 132], [430, 240, 240, 750, 750, 365], clamp) + (frame % 5 < 2 ? 9 : 0) : hijack ? 170 + n * 18 : 660 + Math.sin(frame / 26) * 28;
  return <Window title="ship.ts — fastuse — Visual Studio Code" icon="⋈" height={height}>
    <div style={{...line, height: 47, background: '#181818', fontSize: 23, color: '#B6BAC2', paddingLeft: 22, gap: 30}}><span>File</span><span>Edit</span><span>Selection</span><span>View</span><span>Terminal</span></div>
    <div style={{...line, height: 50, background: '#181818', color: '#CCC', fontSize: 24}}><div style={{padding: '12px 26px', borderTop: '2px solid #448AFF', background: '#1F1F1F'}}><span style={{color: '#59AAED'}}>TS</span>　ship.ts　×</div></div>
    <div style={{display: 'flex', height: height - 185, overflow: 'hidden'}}>
      {!compact && <div style={{width: 58, borderRight: '1px solid #333', color: '#939393', fontSize: 30, textAlign: 'center', paddingTop: 18, lineHeight: 1.8}}>▱<br/>⌕{height >= 400 && <><br/>⑂</>}</div>}
      <div style={{padding: compact ? '10px 12px' : '21px 12px', fontFamily: T.mono, fontSize: compact ? 28 : 30, lineHeight: compact ? 1.45 : 1.65, flex: 1}}>
        {visibleLines.map((s, i) => <div key={i} style={{whiteSpace: 'pre', background: i === visibleLines.length - 1 ? '#25262A' : undefined}}><span style={{color: '#777', display: 'inline-block', width: 48, paddingLeft: 8}}>{i + 1 + lines.length - visibleLines.length}</span>{syntax(s)}{i === visibleLines.length - 1 && <span style={{borderRight: '2px solid white', opacity: frame % 60 < 42 ? 1 : 0, height: 32}}/>}</div>)}
      </div>
    </div>
    <div style={{...line, height: 32, padding: '0 18px', background: '#181818', color: '#AAA', fontSize: 19, gap: 22}}><span>⑂ main</span><span>✓ 0 problems</span><span style={{marginLeft: 'auto'}}>UTF-8　 TypeScript　 Prettier</span></div>
    <Pointer x={x} y={jump ? interpolate(frame, [30, 36, 60, 66, 125, 132], [228, 350, 350, 140, 140, 310], clamp) : hijack ? 228 : height - 115} color={jump ? T.red : '#FFF'}/>
  </Window>;
};

export const Notepad: React.FC<{frame: number; height?: number}> = ({frame, height = 350}) => {
  const text = frame >= 64 ? 'Launch checklist ready.' : '';
  const menu = frame >= 132 && frame < 180;
  return <Window title="Untitled — Notepad" icon="▤" height={height} aura>
    <div style={{...line, gap: 28, padding: '8px 24px', height: 51, color: '#DDD', fontSize: 26}}><span>File</span><span style={{background: menu ? '#404040' : undefined, borderRadius: 5, padding: '2px 7px'}}>Edit</span><span>View</span><span style={{marginLeft: 'auto'}}>⚙</span></div>
    <div style={{background: '#272727', height: height - 140, padding: '30px 28px', fontFamily: T.mono, fontSize: 32, color: '#F2F2F2'}}>{text}<span style={{borderLeft: '2px solid #CCC', marginLeft: 3}}/></div>
    <div style={{...line, fontSize: 21, height: 33, padding: '0 24px', color: '#B9B9B9', justifyContent: 'space-between'}}><span>Ln 1, Col {text.length + 1}</span><span>100%　 Windows (CRLF)　 UTF-8</span></div>
    {menu && <div style={{position: 'absolute', top: 107, left: 90, width: 300, border: '1px solid #555', background: '#303030', borderRadius: 8, padding: '12px 20px', boxShadow: '0 10px 20px #0005', fontSize: 25, color: '#DDD', lineHeight: 1.8}}>Undo　　Ctrl+Z<br/>Cut　　 Ctrl+X<br/>Copy　　Ctrl+C<br/>Paste　 Ctrl+V</div>}
    <Pointer x={interpolate(frame, [0, 45, 75, 120, 132], [680, 260, 260, 120, 120], clamp)} y={interpolate(frame, [0, 45, 75, 120], [210, 170, 170, 82], clamp)} color={T.blue} label="fastuse" click={frame - 132}/>
  </Window>;
};

export const Browser: React.FC<{frame: number; height?: number}> = ({frame, height = 540}) => {
  const issues = frame >= 155;
  const filled = frame >= 210;
  const sent = frame >= 265;
  return <Window title="Brave" icon="⬡" height={height} aura>
    <div style={{...line, gap: 20, padding: '8px 22px', height: 48, background: '#242428', fontSize: 23, color: '#C7C7CE'}}><div style={{background: '#35353B', padding: '8px 18px', borderRadius: '9px 9px 0 0'}}>◉ fastuse · GitHub　×</div><span>Docs　×</span><span>＋</span></div>
    <div style={{...line, gap: 18, padding: '11px 18px', height: 55, background: '#2C2C32', color: '#B7B8C0', fontSize: 24}}><span>‹　›　⟳</span><div style={{flex: 1, borderRadius: 99, background: '#202024', padding: '7px 20px', fontSize: 23}}>⌑　github.com/anassagd432/fastuse{issues ? '/issues' : ''}</div><span style={{color: '#F57C48'}}>⬡</span></div>
    <div style={{height: height - 188, background: '#0D1117', padding: '24px 29px', color: '#D6DBE3', fontSize: 26}}>
      <div style={{...line, gap: 16, paddingBottom: 22, borderBottom: '1px solid #30363D'}}><svg width="34" height="34" viewBox="0 0 24 24" fill="#E8EBF1"><path d="M12 .7A11.5 11.5 0 0 0 8.36 23c.57.1.79-.25.79-.55v-2.14c-3.2.7-3.88-1.36-3.88-1.36-.52-1.33-1.28-1.69-1.28-1.69-1.05-.72.08-.7.08-.7 1.16.09 1.77 1.19 1.77 1.19 1.03 1.76 2.7 1.25 3.36.96.1-.75.4-1.25.73-1.54-2.56-.29-5.25-1.28-5.25-5.69 0-1.25.45-2.28 1.18-3.08-.12-.29-.51-1.46.11-3.04 0 0 .97-.31 3.16 1.18A11 11 0 0 1 12 6.15c.98 0 1.96.13 2.88.39 2.19-1.49 3.15-1.18 3.15-1.18.63 1.58.24 2.75.12 3.04.73.8 1.18 1.83 1.18 3.08 0 4.42-2.7 5.4-5.27 5.69.42.36.78 1.06.78 2.14v3.14c0 .31.21.66.79.55A11.5 11.5 0 0 0 12 .7Z"/></svg><span>anassagd432 / <b>fastuse</b></span><div style={{marginLeft: 'auto', width: 35, height: 35, background: '#B49D7C', borderRadius: '50%', color: '#201F1A', textAlign: 'center', fontSize: 23}}>A</div></div>
      <div style={{...line, gap: 35, height: 70, borderBottom: '1px solid #30363D'}}><span>〈〉 Code</span><span style={{borderBottom: issues ? '3px solid #F78166' : undefined, padding: '19px 0'}}>◉ Issues</span><span>⑂ Pull requests</span></div>
      {issues ? <><div style={{marginTop: 27, padding: '14px 18px', background: '#010409', border: `1px solid ${filled ? '#448AFF' : '#30363D'}`, borderRadius: 7, fontFamily: T.mono, fontSize: 28}}>⌕　{filled ? 'is:open' : 'Search all issues'}{filled && !sent && '│'}</div><div style={{marginTop: 25, color: sent ? '#D6DBE3' : '#8B949E', fontSize: 27}}>{sent ? '◉  Open issues' : 'Filter issues in this repository'}</div></> : <><div style={{marginTop: 28, ...line, gap: 25}}><span style={{border: '1px solid #30363D', borderRadius: 6, padding: '8px 15px'}}>⑂ main　⌄</span><span>Go to file</span><span style={{marginLeft: 'auto', color: '#8B949E'}}>Public repository</span></div>{['src', 'README.md'].map(x => <div key={x} style={{borderBottom: '1px solid #21262D', padding: '15px 8px', fontSize: 26}}><span style={{color: '#73A8EF'}}>▱</span>　{x}</div>)}</>}
    </div>
    <Pointer x={interpolate(frame, [0, 130, 155, 190, 210, 265], [700, 270, 270, 440, 440, 590], clamp)} y={interpolate(frame, [0, 130, 155, 190, 210, 265], [350, 275, 275, 355, 355, 370], clamp)} color={T.blue} click={frame - 155} label="fastuse"/>
  </Window>;
};

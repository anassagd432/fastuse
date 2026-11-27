import {useEffect, useState} from 'react';
import {continueRender, delayRender, useCurrentFrame, useVideoConfig} from 'remotion';

/** Render-time diagnostics, enabled only by the check:layouts script. */
export const LayoutAudit = () => {
  const [handle] = useState(() => delayRender('Checking layout and local fonts'));
  const frame = useCurrentFrame();
  const {width, height} = useVideoConfig();
  useEffect(() => {
    document.fonts.ready.then(() => {
      const errors: string[] = [];
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      let node: Node | null;
      while ((node = walker.nextNode())) {
        if (!node.textContent?.trim() || ['SCRIPT', 'STYLE'].includes(node.parentElement?.tagName ?? '')) continue;
        const parent = node.parentElement;
        if (!parent || getComputedStyle(parent).visibility === 'hidden') continue;
        const range = document.createRange();
        range.selectNodeContents(node);
        for (const r of Array.from(range.getClientRects())) {
          if (r.width === 0 || r.height === 0) continue;
          if (r.x < 0 || r.y < 0 || r.right > width + 1 || r.bottom > height + 1) errors.push(`Outside frame: ${node.textContent.slice(0, 70)}`);
          let p: HTMLElement | null = parent;
          while (p) {
            const s = getComputedStyle(p);
            const b = p.getBoundingClientRect();
            if (['hidden', 'clip'].includes(s.overflowX) && (r.x < b.x - 2 || r.right > b.right + 2)) errors.push(`Horizontal clip: ${node.textContent.slice(0, 70)}`);
            if (['hidden', 'clip'].includes(s.overflowY) && (r.y < b.y - 2 || r.bottom > b.bottom + 2)) errors.push(`Vertical clip: ${node.textContent.slice(0, 70)}`);
            p = p.parentElement;
          }
        }
      }
      if (!document.fonts.check('30px Inter') || !document.fonts.check('30px "JetBrains Mono"')) errors.push('Missing bundled font');
      console.log(`LAYOUT_AUDIT ${JSON.stringify({frame, width, height, errors: [...new Set(errors)]})}`);
      continueRender(handle);
    }).catch((error) => {console.error(error); continueRender(handle);});
  }, [frame, width, height, handle]);
  return null;
};

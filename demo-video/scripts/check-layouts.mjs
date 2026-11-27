import {bundle} from '@remotion/bundler';
import {openBrowser, renderStill, selectComposition} from '@remotion/renderer';
import {mkdir, writeFile} from 'node:fs/promises';
import path from 'node:path';

const serveUrl = await bundle({entryPoint: path.resolve('src/index.ts'), outDir: path.resolve('out/qa-bundle')});
const browser = await openBrowser('chrome');
const frames = process.argv[2] ? process.argv[2].split(',').map(Number) : [35, 180, 300, 380, 475, 560, 690, 810, 890, 1010, 1180, 1330, 1450, 1499];
const report = [];
await mkdir('out/stills', {recursive: true});
try {
  for (const id of ['FastuseVertical', 'FastuseLandscape']) {
    const composition = await selectComposition({serveUrl, id, puppeteerInstance: browser});
    for (const frame of frames) {
      await renderStill({serveUrl, composition, frame, puppeteerInstance: browser,
        inputProps: {audit: true}, output: `out/stills/${id}-${frame}.png`,
        onBrowserLog: (log) => {
          const index = log.text.indexOf('LAYOUT_AUDIT ');
          if (index >= 0) report.push({id, ...JSON.parse(log.text.slice(index + 13))});
        },
      });
      console.log(`${id}: ${frame}`);
    }
  }
} finally {
  await browser.close({silent: true});
}
await writeFile('out/layout-report.json', JSON.stringify(report, null, 2));
const errors = report.filter(x => x.errors.length);
console.log(JSON.stringify(errors, null, 2));
if (report.length < frames.length * 2 || errors.length) process.exitCode = 1;

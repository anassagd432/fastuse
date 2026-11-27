import {loadFont} from '@remotion/fonts';
import {staticFile} from 'remotion';

// Bundled fonts: renders never depend on a font CDN or installed system fonts.
export const fontsReady = Promise.all([
  loadFont({family: 'Inter', url: staticFile('fonts/InterVariable.woff2'), weight: '100 900'}),
  loadFont({family: 'JetBrains Mono', url: staticFile('fonts/JetBrainsMono-Regular.woff2'), weight: '400'}),
]);

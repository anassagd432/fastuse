import React from 'react';
import {Composition} from 'remotion';
import {FastuseVideo, TOTAL_FRAMES} from './FastuseVideo';

export const RemotionRoot: React.FC = () => <>
  <Composition id="FastuseVertical" component={FastuseVideo} durationInFrames={TOTAL_FRAMES} fps={60} width={1080} height={1920}/>
  <Composition id="FastuseLandscape" component={FastuseVideo} durationInFrames={TOTAL_FRAMES} fps={60} width={1920} height={1080}/>
</>;

import MP4Box from 'mp4box';

import type { Input, RegisterInputResult } from '../input';
import type { InstanceContext } from '../instance';
import { MAIN_SAMPLE_RATE } from '../AudioMixer';
import type { Input as CoreInput } from '@swmansion/smelter-core';

export class Mp4Input implements Input {
  private inputId: string;
  private ctx: InstanceContext;

  constructor(inputId: string, ctx: InstanceContext) {
    this.inputId = inputId;
    this.ctx = ctx;
  }

  public async terminate(): Promise<void> {
    await this.ctx.audioMixer.removeInput(this.inputId);
  }
}

export async function handleRegisterMp4Input(
  ctx: InstanceContext,
  inputId: string,
  request: CoreInput.RegisterMp4InputRequest
): Promise<RegisterInputResult> {
  let arrayBuffer: ArrayBuffer;
  if (request.blob) {
    arrayBuffer = await request.blob.arrayBuffer();
  } else if (request.url) {
    const response = await fetch(request.url);
    if (!response.ok) {
      throw new Error(
        `Failed to fetch MP4 file from ${request.url}: ${response.status} ${response.statusText}`
      );
    }
    arrayBuffer = await response.arrayBuffer();
  } else {
    throw new Error('mp4 URL or Blob is required');
  }

  const metadata = await parseMp4(arrayBuffer);

  let messagePort;
  if (metadata.audio?.sampleRate === MAIN_SAMPLE_RATE) {
    messagePort = ctx.audioMixer.addWorkletInput(inputId, metadata.audio.channelCount);
  } else if (metadata.audio) {
    messagePort = await ctx.audioMixer.addWorkletInputWithResample(
      inputId,
      metadata.audio.sampleRate,
      metadata.audio.channelCount
    );
  }

  return {
    input: new Mp4Input(inputId, ctx),
    workerMessage: [
      {
        type: 'registerInput',
        inputId,
        input: {
          type: 'mp4',
          arrayBuffer,
          audioWorkletMessagePort: messagePort,
        },
      },
      [...(messagePort ? [messagePort] : []), arrayBuffer],
    ],
  };
}

type Mp4Metadata = {
  audio?: {
    sampleRate: number;
    channelCount: number;
  };
};

async function parseMp4(buffer: ArrayBuffer): Promise<Mp4Metadata> {
  (buffer as any).fileStart = 0;

  const file = MP4Box.createFile();

  let settled = false;
  const result = new Promise<Mp4Metadata>((res, rej) => {
    file.onReady = info => {
      settled = true;
      try {
        res(parseMp4Info(info));
      } catch (err: any) {
        rej(err);
      }
    };
    file.onError = (error: string) => {
      settled = true;
      rej(new Error(error));
    };
  });

  // The whole file is appended at once, so `onReady` or `onError` is called synchronously
  // if the file is a valid MP4.
  file.appendBuffer(buffer as any);
  if (!settled) {
    throw new Error('Failed to parse MP4 file: "moov" box not found.');
  }
  return result;
}

function parseMp4Info(info: MP4Box.MP4Info): Mp4Metadata {
  const audioTrack = info.audioTracks[0];
  if (!audioTrack?.audio.sample_rate) {
    return {};
  }
  return {
    audio: {
      sampleRate: audioTrack.audio.sample_rate,
      channelCount: audioTrack.audio.channel_count || 2,
    },
  };
}

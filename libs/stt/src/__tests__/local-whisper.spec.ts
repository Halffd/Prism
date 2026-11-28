import type { STTRequest } from '@prism/shared-types';
import { LocalWhisperSTTService, type LocalWhisperHost } from '../index';

/**
 * Local Whisper CLI transcription: a file path in, a transcript out.
 *
 * The host hooks are injected, so these tests assert the argv the service
 * builds for each dialect, the way it stages a recording, and the JSON it
 * parses — with no binary on the machine and no microphone anywhere.
 */

/** A host that records its calls and answers from a fixture. */
function recordingHost(files: Record<string, string> = {}): {
  host: LocalWhisperHost;
  calls: { command: string; args: string[] }[];
  writes: string[];
} {
  const calls: { command: string; args: string[] }[] = [];
  const writes: string[] = [];
  const host: LocalWhisperHost = {
    async run(command, args) {
      calls.push({ command, args });
      return { stdout: '', stderr: '' };
    },
    async writeTemp(bytes, hint) {
      writes.push(hint);
      return `/tmp/${hint.replace(/[^\w.-]/g, '_')}`;
    },
    async readText(path) {
      const body = files[path];
      if (body === undefined) {
        throw new Error(`ENOENT: no such file ${path}`);
      }
      return body;
    },
  };
  return { host, calls, writes };
}

/** whisper.cpp's JSON: per-segment millisecond offsets. */
const WHISPER_CPP_JSON = JSON.stringify({
  transcription: [
    { offsets: { from: 0, to: 1200 }, text: ' Hello world.' },
    { offsets: { from: 1200, to: 2600 }, text: ' This is a test.' },
  ],
});

/** openai-whisper's JSON: seconds and logprobs. */
const OPENAI_JSON = JSON.stringify({
  text: 'Hello world. This is a test.',
  language: 'en',
  segments: [
    { start: 0, end: 1.2, text: ' Hello world.', avg_logprob: -0.2 },
    { start: 1.2, end: 2.6, text: ' This is a test.', avg_logprob: -0.4 },
  ],
});

const fileRequest: STTRequest = {
  audio: new Blob(['unused'], { type: 'audio/webm' }),
  filePath: '/home/user/audio/video.mp3',
};

describe('LocalWhisperSTTService', () => {
  it('transcribes a file path with the whisper.cpp dialect', async () => {
    const { host, calls, writes } = recordingHost({
      '/tmp/out.json': WHISPER_CPP_JSON,
    });
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host },
    );

    const result = await service.transcribe(fileRequest);

    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.value.text).toBe('Hello world. This is a test.');
    expect(result.value.duration).toBeCloseTo(2.6);
    expect(result.value.segments).toHaveLength(2);
    expect(result.value.segments?.[0]).toMatchObject({
      text: 'Hello world.',
      start: 0,
      end: 1.2,
    });

    // The audio file the agent named is passed straight to the CLI; no
    // recording is staged and no key is sent.
    expect(calls).toEqual([
      {
        command: 'whisper-cli',
        args: [
          '-m',
          'ggml-base.bin',
          '-f',
          '/home/user/audio/video.mp3',
          '-oj',
          '-of',
          '/tmp/out',
        ],
      },
    ]);
    expect(writes).toEqual(['out']);
  });

  it('passes the language and the configured model', async () => {
    const { host, calls } = recordingHost({
      '/tmp/out.json': WHISPER_CPP_JSON,
    });
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '', model: 'ggml-small.bin' },
      { host, command: 'main' },
    );

    await service.transcribe({ ...fileRequest, language: 'de' });

    expect(calls[0].args).toEqual([
      '-m',
      'ggml-small.bin',
      '-f',
      '/home/user/audio/video.mp3',
      '-oj',
      '-of',
      '/tmp/out',
      '-l',
      'de',
    ]);
    expect(calls[0].command).toBe('main');
  });

  it('speaks openai-whisper flags and parses its JSON', async () => {
    const { host, calls } = recordingHost({
      '/tmp/out/video.json': OPENAI_JSON,
    });
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host, dialect: 'openai-whisper', model: 'small' },
    );

    const result = await service.transcribe({
      ...fileRequest,
      filePath: '/srv/clip/video.wav',
    });

    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.value.text).toBe('Hello world. This is a test.');
    expect(result.value.language).toBe('en');
    expect(result.value.segments?.[0].confidence).toBeCloseTo(Math.exp(-0.2));
    expect(calls[0]).toEqual({
      command: 'whisper',
      args: [
        '/srv/clip/video.wav',
        '--model',
        'small',
        '--output_format',
        'json',
        '--output_dir',
        '/tmp/out',
      ],
    });
  });

  it('stages recorded bytes on a host with a filesystem', async () => {
    const { host, calls, writes } = recordingHost({
      '/tmp/out.json': WHISPER_CPP_JSON,
    });
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host },
    );

    const result = await service.transcribe({
      audio: new Blob([new Uint8Array([1, 2, 3])], { type: 'audio/webm' }),
    });

    expect(result.ok).toBe(true);
    expect(writes).toEqual(['input.webm', 'out']);
    expect(calls[0].args).toContain('/tmp/input.webm');
  });

  it('reports a CLI that is not installed', async () => {
    const host: LocalWhisperHost = {
      async run() {
        throw new Error('spawn whisper-cli ENOENT');
      },
      async writeTemp(_bytes, hint) {
        return `/tmp/${hint}`;
      },
      async readText(path) {
        throw new Error(`ENOENT: no such file ${path}`);
      },
    };
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host },
    );

    const result = await service.transcribe(fileRequest);

    expect(result.ok).toBe(false);
    if (result.ok) return;
    expect(result.error).toContain('whisper-cli');
    expect(result.error).toContain('not installed');
  });

  it('reports a run that produced no transcript', async () => {
    const { host } = recordingHost();
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host },
    );

    const result = await service.transcribe(fileRequest);

    expect(result.ok).toBe(false);
    if (result.ok) return;
    expect(result.error).toContain('wrote no transcript');
  });

  it('asks for audio when the request carries neither file nor bytes', async () => {
    const { host } = recordingHost();
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host },
    );

    const result = await service.transcribe({ audio: new Blob() });

    expect(result.ok).toBe(false);
    if (result.ok) return;
    expect(result.error).toContain('no audio to transcribe');
  });

  it('refuses on a host that cannot run a subprocess', async () => {
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host: null as unknown as LocalWhisperHost },
    );

    const result = await service.transcribe(fileRequest);

    expect(result.ok).toBe(false);
    if (result.ok) return;
    expect(result.error).toContain('subprocess');
  });

  it('has no microphone step at all', async () => {
    const { host, calls } = recordingHost({
      '/tmp/output.json': WHISPER_CPP_JSON,
    });
    const service = new LocalWhisperSTTService(
      { provider: 'openai', apiKey: '' },
      { host },
    );

    await service.transcribe(fileRequest);

    // The only process spawned is the transcription CLI; nothing asks
    // for an audio device.
    expect(calls).toHaveLength(1);
    expect(calls[0].command).not.toMatch(/record|capture|mic/i);
  });
});

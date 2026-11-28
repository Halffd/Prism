import { BUILTIN_TOOLS, BuiltinToolExecutor } from '../index';

/**
 * The agent's file-transcription tool.
 *
 * The point of these tests is the separation: the tool reads a file
 * path and returns text. It never asks for an audio device, and it is
 * classified as file access — so a policy that blocks microphones has
 * nothing to block here.
 */

/** A transcriber that records what it was handed. */
function recordingTranscriber(): {
  transcriber: {
    transcribeFile(path: string, language?: string): Promise<string>;
  };
  calls: { path: string; language?: string }[];
} {
  const calls: { path: string; language?: string }[] = [];
  return {
    calls,
    transcriber: {
      async transcribeFile(path, language) {
        calls.push({ path, language });
        return 'the transcript';
      },
    },
  };
}

describe('transcribe_audio_file', () => {
  it('is advertised with a file path, not a microphone', () => {
    const tool = BUILTIN_TOOLS.find((t) => t.name === 'transcribe_audio_file');
    expect(tool).toBeDefined();
    expect(tool?.parameters).toEqual({
      path: 'string',
      language: 'optional string',
    });
    const description = tool?.description.toLowerCase() ?? '';
    // The schema is a file path and a language; the only mention of a
    // microphone is the statement that none is involved.
    expect(description).toContain('no microphone');
    expect(description).toContain('audio file');
    expect(description).not.toMatch(/record|capture|getUserMedia|audio input/);
  });

  it('passes the file path to the transcription backend', async () => {
    const { transcriber, calls } = recordingTranscriber();
    const executor = new BuiltinToolExecutor();
    executor.setAudioFileTranscriber(transcriber);

    const result = await executor.execute(
      'transcribe_audio_file',
      '/home/user/audio/video.mp3',
    );

    expect(result).toBe('the transcript');
    expect(calls).toEqual([
      { path: '/home/user/audio/video.mp3', language: undefined },
    ]);
  });

  it('reads a JSON argument with a language', async () => {
    const { transcriber, calls } = recordingTranscriber();
    const executor = new BuiltinToolExecutor();
    executor.setAudioFileTranscriber(transcriber);

    const result = await executor.execute(
      'transcribe_audio_file',
      '{"path":"/srv/clip.wav","language":"de"}',
    );

    expect(result).toBe('the transcript');
    expect(calls).toEqual([{ path: '/srv/clip.wav', language: 'de' }]);
  });

  it('accepts a path and language as two words', async () => {
    const { transcriber, calls } = recordingTranscriber();
    const executor = new BuiltinToolExecutor();
    executor.setAudioFileTranscriber(transcriber);

    await executor.execute('transcribe_audio_file', '/srv/clip.wav en');

    expect(calls).toEqual([{ path: '/srv/clip.wav', language: 'en' }]);
  });

  it('refuses with a file-access answer when the host has no backend', async () => {
    const executor = new BuiltinToolExecutor();

    const result = await executor.execute(
      'transcribe_audio_file',
      '/home/user/audio/video.mp3',
    );

    // Same posture as read_file: the host cannot read files, so it says
    // so. Nothing here mentions a microphone or a permission prompt for
    // audio input.
    expect(result).toContain('Denied');
    expect(result).toContain('cannot read files');
    expect(result.toLowerCase()).not.toContain('microphone');
  });

  it('reports an empty transcript instead of pretending it worked', async () => {
    const executor = new BuiltinToolExecutor();
    executor.setAudioFileTranscriber({
      async transcribeFile() {
        return '   ';
      },
    });

    const result = await executor.execute(
      'transcribe_audio_file',
      '/srv/clip.wav',
    );

    expect(result).toContain('empty');
  });

  it('surfaces a backend failure as a message the agent can read', async () => {
    const executor = new BuiltinToolExecutor();
    executor.setAudioFileTranscriber({
      async transcribeFile() {
        throw new Error('whisper CLI is not installed');
      },
    });

    const result = await executor.execute(
      'transcribe_audio_file',
      '/srv/clip.wav',
    );

    expect(result).toContain('whisper CLI is not installed');
  });

  it('asks for a path when the argument carries none', async () => {
    const executor = new BuiltinToolExecutor();

    const result = await executor.execute('transcribe_audio_file', '   ');

    expect(result).toContain('no file path');
  });
});

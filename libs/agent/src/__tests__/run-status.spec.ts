import {
  ListenerObserver,
  noRunObserver,
  RunTracker,
  TrackerObserver,
  transitionAllowed,
  type BlockedOn,
  type RunUpdate,
  type RunStatus,
} from '../runs';

/**
 * Run status for the browser agents, mirroring the core's model.
 *
 * These tests pin the same rules the Rust side pins — forward-or-nowhere
 * transitions, the gate a blocked run holds, a terminal record — so the
 * extension's status list means what the desktop's means.
 */

/** A blocked update holding one gate. */
function blocked(task: string, tool: string, input: string): RunUpdate {
  return {
    status: 'blocked',
    task,
    blockedOn: { tool, input } satisfies BlockedOn,
  };
}

describe('run status transitions', () => {
  it('walks a run forward through its states', () => {
    expect(transitionAllowed('idle', 'working')).toBeNull();
    expect(transitionAllowed('working', 'blocked')).toBeNull();
    expect(transitionAllowed('blocked', 'working')).toBeNull();
    expect(transitionAllowed('working', 'done')).toBeNull();
  });

  it('does not let a finished run resurrect', () => {
    expect(transitionAllowed('done', 'working')).toContain('done -> working');
    expect(transitionAllowed('done', 'done')).toBeNull();
  });

  it('does not let a run block twice without resuming', () => {
    expect(transitionAllowed('blocked', 'blocked')).toContain(
      'blocked -> blocked',
    );
  });

  it('does not slide back to idle', () => {
    expect(transitionAllowed('working', 'idle')).not.toBeNull();
    expect(transitionAllowed('blocked', 'idle')).not.toBeNull();
  });
});

describe('RunTracker', () => {
  it('keeps one record per run in start order', () => {
    const tracker = new RunTracker();
    tracker.update('b', { status: 'working', task: 'second' });
    tracker.update('a', { status: 'working', task: 'first' });
    expect(tracker.list().map((r) => r.id)).toEqual(['b', 'a']);
  });

  it('records the gate a blocked run holds', () => {
    const tracker = new RunTracker();
    tracker.update('r1', { status: 'working', task: 't', step: 1 });
    tracker.update('r1', blocked('t', 'write_file', 'notes.md'));
    const record = tracker.record('r1');
    expect(record?.status).toBe('blocked');
    expect(record?.blockedOn?.tool).toBe('write_file');
    expect(record?.updates).toBe(2);
    expect(tracker.blocked()).toHaveLength(1);
    expect(tracker.hasBlocked()).toBe(true);
  });

  it('clears the gate when the run resumes', () => {
    const tracker = new RunTracker();
    tracker.update('r1', blocked('t', 'shell', 'ls'));
    tracker.update('r1', { status: 'working', task: 't', step: 2 });
    const record = tracker.record('r1');
    expect(record?.status).toBe('working');
    expect(record?.blockedOn).toBeUndefined();
  });

  it('refuses an illegal update and leaves the record alone', () => {
    const tracker = new RunTracker();
    tracker.update('r1', { status: 'working', task: 't', step: 1 });
    const refusal = tracker.update('r1', {
      status: 'working',
      task: 't',
      step: 2,
    });
    expect(refusal).toContain('working -> working');
    expect(tracker.record('r1')?.step).toBe(1);
    expect(tracker.record('r1')?.updates).toBe(1);
  });

  it('keeps the answer of a finished run and refuses more updates', () => {
    const tracker = new RunTracker();
    tracker.update('r1', { status: 'working', task: 't', step: 0 });
    tracker.update('r1', {
      status: 'done',
      task: 't',
      step: 3,
      detail: 'the answer',
    });
    expect(tracker.record('r1')?.detail).toBe('the answer');
    expect(tracker.update('r1', { status: 'working', task: 't' })).toContain(
      'done -> working',
    );
    expect(tracker.record('r1')?.step).toBe(3);
  });

  it('frees an id once cleared', () => {
    const tracker = new RunTracker();
    tracker.update('r1', { status: 'working', task: 't' });
    tracker.clear();
    expect(tracker.list()).toHaveLength(0);
    tracker.update('r1', { status: 'working', task: 't' });
    expect(tracker.list()).toHaveLength(1);
  });

  it('filters by status', () => {
    const tracker = new RunTracker();
    tracker.update('a', { status: 'working', task: 'a' });
    tracker.update('b', blocked('b', 'shell', 'rm -rf /'));
    tracker.update('c', { status: 'done', task: 'c', detail: 'ok' });
    expect(tracker.withStatus('working').map((r) => r.id)).toEqual(['a']);
    expect(tracker.withStatus('done').map((r) => r.id)).toEqual(['c']);
    expect(tracker.blocked().map((r) => r.id)).toEqual(['b']);
  });
});

describe('observers', () => {
  it('a tracker observes its own runs', () => {
    const tracker = new RunTracker();
    const observer = new TrackerObserver(tracker);
    observer.observe('r1', { status: 'working', task: 't', step: 1 });
    observer.observe('r1', blocked('t', 'echo', 'hi'));
    expect(tracker.record('r1')?.status).toBe('blocked');
    expect(tracker.record('r1')?.blockedOn?.input).toBe('hi');
  });

  it('a tracker drops what the tracker refuses', () => {
    const tracker = new RunTracker();
    const observer = new TrackerObserver(tracker);
    observer.observe('r1', { status: 'working', task: 't' });
    observer.observe('r1', { status: 'working', task: 't' });
    expect(tracker.record('r1')?.updates).toBe(1);
  });

  it('a listener observer forwards each update', () => {
    const seen: Array<{ id: string; status: RunStatus; tool?: string }> = [];
    const observer = new ListenerObserver((id, update) => {
      seen.push({
        id,
        status: update.status,
        ...(update.blockedOn ? { tool: update.blockedOn.tool } : {}),
      });
    });
    observer.observe('r1', { status: 'working', task: 't' });
    observer.observe('r1', blocked('t', 'write_file', 'a.md'));
    expect(seen).toEqual([
      { id: 'r1', status: 'working' },
      { id: 'r1', status: 'blocked', tool: 'write_file' },
    ]);
  });

  it('the default observer does nothing', () => {
    expect(() =>
      noRunObserver.observe('r1', { status: 'done', task: 't' }),
    ).not.toThrow();
  });
});

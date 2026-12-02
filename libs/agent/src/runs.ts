/**
 * Run status for the browser agents, mirroring `prism_core::runs`.
 *
 * The same "which agent needs you?" question the desktop run list
 * answers, in the one host the core cannot reach: the extension and the
 * web app run their agent loop in TypeScript. Two implementations of one
 * model is not ideal, but the alternative — shipping a browser host the
 * core's Rust cannot serve — is worse; the shapes, the labels and the
 * transition rules stay identical so the surfaces agree on what a
 * status means.
 */

/** Where a run is right now. */
export type RunStatus = 'idle' | 'working' | 'blocked' | 'done';

/** What a blocked run is waiting for. */
export interface BlockedOn {
  tool: string;
  input: string;
}

/** One transition a reporter observes. */
export interface RunUpdate {
  status: RunStatus;
  task: string;
  step?: number;
  blockedOn?: BlockedOn;
  detail?: string;
}

/** One run, as the tracker holds it. */
export interface RunRecord {
  id: string;
  task: string;
  status: RunStatus;
  step: number;
  updates: number;
  blockedOn?: BlockedOn;
  detail?: string;
}

/** Whether a transition is legal; `null` when it is, the reason when not.
 *
 * The rule is "forward or nowhere": a run may become busier, may wait,
 * may resume, and may finish — but a finished run does not come back,
 * and a run that is already waiting does not wait twice.
 */
export function transitionAllowed(
  from: RunStatus,
  to: RunStatus,
): string | null {
  let legal: boolean;
  switch (to) {
    case 'working':
      legal = from === 'idle' || from === 'blocked';
      break;
    case 'blocked':
      legal = from === 'working' || from === 'idle';
      break;
    case 'done':
      legal = true;
      break;
    default:
      legal = false;
  }
  return legal ? null : `illegal run transition: ${from} -> ${to}`;
}

/** What a run reports through. */
export interface RunObserver {
  observe(id: string, update: RunUpdate): void;
}

/** The observer a host installs when nobody is watching. */
export const noRunObserver: RunObserver = {
  observe() {
    /* nothing is watching */
  },
};

/**
 * The in-memory list of runs a window shows.
 *
 * One tracker per surface: the panel renders its list, a CLI prints it,
 * and a caller waits on it. Illegal transitions are refused with the
 * reason and the record is left alone — a host that reports nonsense
 * must not corrupt the list the window is showing.
 */
export class RunTracker {
  private runs = new Map<string, RunRecord>();
  private order: string[] = [];

  /** Take one transition for `id`; `null` when accepted. */
  update(id: string, update: RunUpdate): string | null {
    const existing = this.runs.get(id);
    const from: RunStatus = existing?.status ?? 'idle';
    const refused = transitionAllowed(from, update.status);
    if (refused) {
      return refused;
    }
    const blockedOn =
      update.status === 'blocked' ? update.blockedOn : undefined;
    const detail = update.status === 'done' ? update.detail : undefined;
    if (!existing) {
      this.order.push(id);
    }
    this.runs.set(id, {
      id,
      task: update.task,
      status: update.status,
      step: update.step ?? 0,
      updates: (existing?.updates ?? 0) + 1,
      ...(blockedOn ? { blockedOn } : {}),
      ...(detail ? { detail } : {}),
    });
    return null;
  }

  /** Forget every run, so an id is reusable. */
  clear(): void {
    this.runs.clear();
    this.order = [];
  }

  /** The run, if the tracker knows it. */
  record(id: string): RunRecord | undefined {
    return this.runs.get(id);
  }

  /** Every run, in the order they were first reported. */
  list(): RunRecord[] {
    return this.order
      .map((id) => this.runs.get(id))
      .filter((record): record is RunRecord => record !== undefined);
  }

  /** Every run in one status. */
  withStatus(status: RunStatus): RunRecord[] {
    return this.list().filter((record) => record.status === status);
  }

  /** The runs holding a gate — the list a person actually reads. */
  blocked(): RunRecord[] {
    return this.withStatus('blocked');
  }

  /** True when any run is blocked. */
  hasBlocked(): boolean {
    return this.blocked().length > 0;
  }
}

/** A tracker observes its own runs: this is the adapter a host hands to
 *  the agent loop. A refused transition is dropped — the host chose the
 *  tracker's rules when it installed it, and a loop must not fail over
 *  status. */
export class TrackerObserver implements RunObserver {
  constructor(private readonly tracker: RunTracker) {}

  observe(id: string, update: RunUpdate): void {
    this.tracker.update(id, update);
  }
}

/** Report updates into a listener (a React state setter, a console, a
 *  socket). */
export class ListenerObserver implements RunObserver {
  constructor(
    private readonly listener: (id: string, update: RunUpdate) => void,
  ) {}

  observe(id: string, update: RunUpdate): void {
    this.listener(id, update);
  }
}

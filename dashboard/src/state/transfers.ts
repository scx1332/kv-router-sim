// Bulk transfers waiting to be animated. Kept outside React state: the
// topology canvas reads this buffer in its own requestAnimationFrame loop.

import type { TransferEvent } from '../api/types';

export interface LiveTransfer {
  ev: TransferEvent;
  /** performance.now() when the event reached the browser. */
  seen: number;
}

const CAP = 400;

class TransferBuffer {
  items: LiveTransfer[] = [];
  /** Transfers we skipped because too many were on screen. */
  skipped = 0;

  /**
   * Events arrive in batches (~10 per second) that can span many simulated
   * seconds at high speed; spreading their visual start over one batch period
   * in simulated-time order keeps fast replays from moving in lockstep.
   */
  push(evs: readonly TransferEvent[], wallMs: number, spreadMs = 100) {
    if (!evs.length) return;
    let lo = Infinity;
    let hi = -Infinity;
    for (const ev of evs) {
      lo = Math.min(lo, ev.at_us);
      hi = Math.max(hi, ev.at_us);
    }
    const span = hi - lo;
    for (const ev of evs) this.items.push({ ev, seen: wallMs + (span > 0 ? ((ev.at_us - lo) / span) * spreadMs : 0) });
    if (this.items.length > CAP) {
      const drop = this.items.length - CAP;
      this.items.splice(0, drop);
      this.skipped += drop;
    }
  }

  clear() {
    this.items = [];
    this.skipped = 0;
  }
}

export const transfers = new TransferBuffer();

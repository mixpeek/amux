import type { Page } from '@playwright/test';

// Playwright's WebKit on Linux has no MediaRecorder, so a dictation take there
// ends at "Recording not supported". Tests about the microphone or about tabs,
// and not about the audio, give such a browser this recorder. A browser that has
// its own keeps it.
export async function standInRecorder(page: Page) {
  await page.addInitScript(() => {
    const w = window as any;
    if (w.MediaRecorder && !w.__noRecorder) return;
    w.MediaRecorder = class {
      static isTypeSupported(t: string) { return t === 'audio/mp4'; }
      state = 'inactive'; mimeType = 'audio/mp4'; timer: any = 0;
      ondataavailable: any = null; onstop: any = null; onerror: any = null;
      constructor(public stream: MediaStream) {}
      private slice() { this.ondataavailable?.({ data: new Blob(['stand-in'.repeat(w.__standInRepeat || 1)], { type: this.mimeType }) }); }
      start(ms?: number) { this.state = 'recording'; if (ms) this.timer = setInterval(() => this.slice(), ms); }
      stop() {
        if (this.state === 'inactive') return;
        clearInterval(this.timer); this.state = 'inactive';
        setTimeout(() => { this.slice(); this.onstop?.(); }, 0);
      }
    };
  });
}

"use strict";

// Runs on the audio thread and hands the microphone's sound to the page, 50 ms at a time.
class Recorder extends AudioWorkletProcessor {
  constructor() {
    super();
    this.start();
    this.port.onmessage = () => {
      this.isStopping = true;
      this.deliver(true);
    };
  }

  start() {
    this.samples = new Int16Array(Math.round(sampleRate / 20));
    this.length = 0;
    this.loudest = 0;
  }

  deliver(isLast) {
    const samples = this.samples.slice(0, this.length);
    this.port.postMessage({ samples, level: this.loudest, isLast }, [samples.buffer]);
    this.start();
  }

  process([[channel]]) {
    if (this.isStopping) return false;
    for (const sample of channel ?? []) {
      const limited = Math.max(-1, Math.min(1, sample));
      this.samples[this.length++] = limited * 32767;
      this.loudest = Math.max(this.loudest, Math.abs(limited));
      if (this.length === this.samples.length) this.deliver(false);
    }
    return true;
  }
}

registerProcessor("recorder", Recorder);

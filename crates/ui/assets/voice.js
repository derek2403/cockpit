// Runs on the audio thread: hands what the microphone hears to the page (src/voice/microphone.rs).

const BLOCK = 2048;

registerProcessor(
  "cockpit-voice",
  class extends AudioWorkletProcessor {
    block = new Float32Array(BLOCK);
    filled = 0;
    isOver = false;

    constructor() {
      super();
      // The page wants the rest, and a word when there is no more.
      this.port.onmessage = () => {
        this.port.postMessage(this.block.slice(0, this.filled));
        this.port.postMessage(null);
        this.isOver = true;
      };
    }

    // The output is left alone, which makes it silence: nothing of this is ever heard.
    process([input]) {
      if (this.isOver) return false;
      const samples = input[0];
      if (!samples) return true;
      for (let at = 0; at < samples.length; ) {
        const part = samples.subarray(at, at + BLOCK - this.filled);
        this.block.set(part, this.filled);
        this.filled += part.length;
        at += part.length;
        if (this.filled === BLOCK) {
          this.port.postMessage(this.block, [this.block.buffer]);
          this.block = new Float32Array(BLOCK);
          this.filled = 0;
        }
      }
      return true;
    }
  },
);

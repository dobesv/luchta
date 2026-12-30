const maxLineBytes = 64 * 1024;
/** How much of a line over the limit is still shown. */
const headBytes = 4096;

/** The first `headBytes` of `line`, less any character that would be cut. */
const headOf = (line: string): string => {
  const bytes = Buffer.from(line);
  let end = headBytes;
  // Back up over UTF-8 continuation bytes to the start of their character.
  while (((bytes[end] ?? 0) & 0xc0) === 0x80) {
    end--;
  }
  // Decoding makes a new string; a slice of `line` could keep all of it alive.
  return bytes.toString('utf8', 0, end);
};

/**
 * Buffers child stdout or stderr into complete lines for runner output. A
 * single line larger than 64 KB is cut to its first 4096 bytes and a note of
 * how much was left out, so the rest is neither held in memory nor sent through
 * the worker protocol.
 */
export class BoundedLineWriter {
  private readonly onLine?: (line: string) => unknown;
  private readonly write: (line: string) => void;
  private buffer = '';
  /** Bytes dropped from the current line; above zero once it is too long. */
  private omittedBytes = 0;

  constructor(
    write: (line: string) => void,
    onLine?: (line: string) => unknown,
  ) {
    this.write = write;
    this.onLine = onLine;
  }

  /** Bytes held for the line that hasn't ended yet. */
  get bufferedBytes(): number {
    return Buffer.byteLength(this.buffer);
  }

  push(chunk: string): void {
    const parts = chunk.split('\n');
    for (const [index, part] of parts.entries()) {
      this.append(part);
      if (index < parts.length - 1) {
        this.flushLine();
      }
    }
  }

  flush(): void {
    if (this.buffer.length > 0 || this.omittedBytes > 0) {
      this.flushLine();
    }
  }

  private append(text: string): void {
    if (this.omittedBytes > 0) {
      this.omittedBytes += Buffer.byteLength(text);
      return;
    }
    this.buffer += text;
    const bytes = Buffer.byteLength(this.buffer);
    if (bytes > maxLineBytes) {
      this.buffer = headOf(this.buffer);
      this.omittedBytes = bytes - Buffer.byteLength(this.buffer);
    }
  }

  private flushLine(): void {
    if (this.omittedBytes > 0) {
      this.write(
        `${this.buffer} [output line exceeded ${maxLineBytes} bytes; ${this.omittedBytes} bytes omitted]`,
      );
      this.buffer = '';
      this.omittedBytes = 0;
      return;
    }
    const line = this.buffer.endsWith('\r')
      ? this.buffer.slice(0, -1)
      : this.buffer;
    this.buffer = '';
    if (this.onLine?.(line) !== true) {
      this.write(line);
    }
  }
}

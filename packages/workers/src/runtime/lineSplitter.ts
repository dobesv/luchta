export interface LineSplitter {
  push(chunk: string): void;
  flush(): void;
}

export const createLineSplitter = (
  onLine: (line: string) => void,
): LineSplitter => {
  let buffer = '';
  return {
    push(chunk: string): void {
      buffer += chunk;
      let index = buffer.indexOf('\n');
      while (index !== -1) {
        let line = buffer.slice(0, index);
        if (line.endsWith('\r')) {
          line = line.slice(0, -1);
        }
        onLine(line);
        buffer = buffer.slice(index + 1);
        index = buffer.indexOf('\n');
      }
    },
    flush(): void {
      if (buffer.length > 0) {
        onLine(buffer);
        buffer = '';
      }
    },
  };
};

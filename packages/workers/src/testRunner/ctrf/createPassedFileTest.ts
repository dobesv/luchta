import path from 'node:path';
import type { CtrfTest } from '../types.ts';

export const createPassedFileTest = (file: string): CtrfTest => {
  return { name: path.basename(file), status: 'passed' };
};

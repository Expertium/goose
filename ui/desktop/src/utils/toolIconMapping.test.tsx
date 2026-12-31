import { describe, expect, it } from 'vitest';
import { getToolCallIcon } from './toolIconMapping';
import { Eye, Terminal } from '../components/icons/toolcalls';

describe('getToolCallIcon native tools', () => {
  it('maps bare native shell and view_image tool calls', () => {
    expect(getToolCallIcon('shell')).toBe(Terminal);
    expect(getToolCallIcon('view_image')).toBe(Eye);
  });
});
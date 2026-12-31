import { describe, expect, it } from 'vitest';
import builtInExtensions from '../../../built-in-extensions.json';
import bundledExtensions from './bundled-extensions.json';
import deprecatedExtensions from './deprecated-bundled-extensions.json';

describe('bundled extension seeds', () => {
  it('does not seed the removed developer or code_execution extensions and deprecates them', () => {
    const builtInIds = builtInExtensions.map((ext) => ext.id);
    const bundledIds = bundledExtensions.map((ext) => ext.id);
    const deprecated = deprecatedExtensions as { id: string; types?: string[] }[];
    const deprecatedIds = deprecated.map((ext) => ext.id);

    for (const id of ['developer', 'code_execution']) {
      expect(builtInIds).not.toContain(id);
      expect(bundledIds).not.toContain(id);
      expect(deprecatedIds).toContain(id);
      expect(deprecated.find((ext) => ext.id === id)?.types).toEqual(['builtin', 'platform']);
    }
  });
});
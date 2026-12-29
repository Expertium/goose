import { describe, it, expect, vi } from 'vitest';
import { render } from '@testing-library/react';
import MarkdownContent from './MarkdownContent';
import { IntlTestWrapper } from '../i18n/test-utils';

const { props } = vi.hoisted(() => ({ props: [] as Record<string, unknown>[] }));

vi.mock('react-markdown', () => ({
  default: (renderProps: Record<string, unknown>) => {
    props.push(renderProps);
    return null;
  },
}));

describe('MarkdownContent streaming stability', () => {
  it('keeps plugin and component references stable as streamed content changes', () => {
    const { rerender } = render(<MarkdownContent content="[Link](https://example.com)" />, {
      wrapper: IntlTestWrapper,
    });
    rerender(<MarkdownContent content="[Link](https://example.com) more text" />);

    expect(props).toHaveLength(2);
    const [first, second] = props;
    expect(second.remarkPlugins).toBe(first.remarkPlugins);
    expect(second.rehypePlugins).toBe(first.rehypePlugins);
    expect(second.components).toBe(first.components);
    expect((second.components as { a: unknown }).a).toBe((first.components as { a: unknown }).a);
  });
});

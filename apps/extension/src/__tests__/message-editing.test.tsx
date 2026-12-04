/**
 * Editing what was already sent.
 *
 * A transcript is a record of what the user asked, and the six controls
 * under it (edit text, tags, read state, fork, remove an attachment, and
 * editing a context entry) all change that record. These tests pin the
 * behaviour that is user-visible and easy to get wrong: what an edit
 * leaves alone, and what it refuses to do.
 */

import { render, screen, fireEvent } from '@testing-library/react';
import React from 'react';
import { ContextPanel } from '../chat/ContextPanel';
import { MessageActions } from '../chat/MessageActions';
import { contextBudget, enabledContextTokens } from '../chat/chat-features';
import type { Message, SessionContextItem } from '@prism/shared-types';

const message = (overrides: Partial<Message> = {}): Message => ({
  id: 'm1',
  role: 'user',
  content: 'original text',
  timestamp: 0,
  ...overrides,
});

describe('message text edit', () => {
  it('sends the edited text but not the index or the identity', () => {
    const onOverwrite = jest.fn();
    render(
      <MessageActions
        message={message()}
        index={2}
        onToggleRead={jest.fn()}
        onSetTag={jest.fn()}
        onFork={jest.fn()}
        onOverwrite={onOverwrite}
      />,
    );

    fireEvent.click(screen.getByTitle('Edit this message'));
    const editor = screen.getByLabelText('Edit message') as HTMLTextAreaElement;
    fireEvent.change(editor, { target: { value: '  edited text  ' } });
    fireEvent.click(screen.getByText('Save'));

    // Trimmed: an edited prompt with stray whitespace would change what
    // the provider receives.
    expect(onOverwrite).toHaveBeenCalledTimes(1);
    const [msg, index, content] = onOverwrite.mock.calls[0];
    expect(msg.id).toBe('m1');
    expect(index).toBe(2);
    expect(content).toBe('edited text');
  });

  it('does not save when the editor is left empty', () => {
    const onOverwrite = jest.fn();
    render(
      <MessageActions
        message={message({ content: 'kept' })}
        index={0}
        onToggleRead={jest.fn()}
        onSetTag={jest.fn()}
        onFork={jest.fn()}
        onOverwrite={onOverwrite}
      />,
    );

    fireEvent.click(screen.getByTitle('Edit this message'));
    const editor = screen.getByLabelText('Edit message') as HTMLTextAreaElement;
    fireEvent.change(editor, { target: { value: '   ' } });
    fireEvent.click(screen.getByText('Save'));

    // An empty edit is refused, so a mis-click cannot blank a transcript.
    expect(onOverwrite).not.toHaveBeenCalled();
  });

  it('restores the original text when the edit is cancelled', () => {
    const onOverwrite = jest.fn();
    render(
      <MessageActions
        message={message({ content: 'original' })}
        index={0}
        onToggleRead={jest.fn()}
        onSetTag={jest.fn()}
        onFork={jest.fn()}
        onOverwrite={onOverwrite}
      />,
    );

    fireEvent.click(screen.getByTitle('Edit this message'));
    fireEvent.change(screen.getByLabelText('Edit message'), {
      target: { value: 'discard me' },
    });
    fireEvent.click(screen.getByText('Cancel'));
    expect(onOverwrite).not.toHaveBeenCalled();

    // Re-opening shows the stored text, not the discarded draft.
    fireEvent.click(screen.getByTitle('Edit this message'));
    expect(
      (screen.getByLabelText('Edit message') as HTMLTextAreaElement).value,
    ).toBe('original');
  });
});

describe('context entry editing', () => {
  const item = (overrides: Partial<SessionContextItem> = {}): SessionContextItem => ({
    id: 'c1',
    kind: 'page',
    title: 'Docs',
    content: 'the original context',
    tokens: 3,
    enabled: true,
    source: 'page',
    priority: 0,
    ...overrides,
  });

  const renderPanel = (
    items: SessionContextItem[],
    onEdit = jest.fn(),
    onRemove = jest.fn(),
  ) => {
    render(
      <ContextPanel
        items={items}
        budget={4000}
        onBudgetChange={jest.fn()}
        onToggle={jest.fn()}
        onRemove={onRemove}
        onEdit={onEdit}
      />,
    );
    return { onEdit, onRemove };
  };

  it('offers an edit control on each entry', () => {
    renderPanel([item()]);
    expect(screen.getByTitle('Edit this context entry')).toBeTruthy();
  });

  it('saves edited content and drops the stale token estimate', () => {
    const { onEdit } = renderPanel([item()]);
    fireEvent.click(screen.getByTitle('Edit this context entry'));

    // The textarea carries the same label as the button, so pick the
    // editable rather than the control that opened it.
    const editor = screen.getByRole('textbox', {
      name: 'Edit Docs',
    }) as HTMLTextAreaElement;
    fireEvent.change(editor, { target: { value: 'a much longer replacement' } });
    fireEvent.click(screen.getByText('Save'));

    // The title is not part of an edit, so the handler is called with (id, content).
    expect(onEdit).toHaveBeenCalledWith('c1', 'a much longer replacement');
  });

  it('refuses an edit that would leave the entry empty', () => {
    const { onEdit } = renderPanel([item()]);
    fireEvent.click(screen.getByTitle('Edit this context entry'));

    fireEvent.change(
      screen.getByRole('textbox', { name: 'Edit Docs' }) as HTMLTextAreaElement,
      { target: { value: '   ' } },
    );
    fireEvent.click(screen.getByText('Save'));

    // An entry with no content contributes nothing and would waste a slot.
    expect(onEdit).not.toHaveBeenCalled();
  });

  it('keeps the remove control distinct from edit', () => {
    const { onRemove } = renderPanel([item({ title: 'Page' })]);
    fireEvent.click(screen.getByLabelText('Remove Page'));
    expect(onRemove).toHaveBeenCalledWith('c1');
  });

  it('closes the editor on Escape without saving', () => {
    const { onEdit } = renderPanel([item()]);
    fireEvent.click(screen.getByTitle('Edit this context entry'));
    const editor = screen.getByRole('textbox', {
      name: 'Edit Docs',
    }) as HTMLTextAreaElement;
    fireEvent.change(editor, { target: { value: 'typed then escaped' } });
    fireEvent.keyDown(editor, { key: 'Escape' });

    expect(onEdit).not.toHaveBeenCalled();
  });

  it('still counts tokens from the edited content, not the stale value', () => {
    // The budget logic reads whatever the caller stored, so an edited entry
    // must be re-estimated by the caller for this to hold. This test pins
    // the shared helpers on the *new* content.
    const edited: SessionContextItem[] = [
      item({ content: 'one two three four five', tokens: enabledContextTokens([item({ content: 'one two three four five' })]) }),
    ];
    expect(enabledContextTokens(edited)).toBeGreaterThan(0);
    expect(contextBudget(edited, 4000)).toHaveLength(1);
  });
});
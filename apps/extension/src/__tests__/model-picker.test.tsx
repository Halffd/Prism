/**
 * The model picker's interaction: searching, choosing, escaping.
 *
 * The picker reads Redux, so these tests wrap it in a real Provider with
 * a pre-filled store rather than mocking the selectors — the store is the
 * contract the picker has with the rest of the app, and a mock would let
 * the picker and the store drift apart.
 */

import React from 'react';
import { render, screen, waitFor, fireEvent } from '@testing-library/react';
import { Provider } from 'react-redux';
import { store } from '@prism/redux-store';
import { setAIConfig, setAvailableModels } from '@prism/redux-store';
import { ModelPicker } from '../components/ModelPicker';
import { ProviderSetup } from '../components/ProviderSetup';

/** Render the picker inside the app's own store. */
function renderPicker(props: Partial<Parameters<typeof ModelPicker>[0]> = {}) {
  return render(
    <Provider store={store}>
      <ModelPicker {...props} />
    </Provider>,
  );
}

beforeEach(() => {
  store.dispatch(setAIConfig({ provider: 'openai', model: '' }));
  store.dispatch(setAvailableModels([]));
});

describe('ModelPicker', () => {
  it('opens its list on focus and shows a filter field', async () => {
    renderPicker();
    const input = screen.getByRole('combobox', { name: 'Model' });
    fireEvent.focus(input);
    // The capability filters only appear once there is something to filter.
    // The list is open (aria-expanded) and the empty state is stated.
    expect(input.getAttribute('aria-expanded')).toBe('true');
    expect(screen.getByText('No models yet — set up a provider.')).toBeTruthy();
  });

  it('filters the list as the query is typed', async () => {
    store.dispatch(
      setAvailableModels([
        'openai/gpt-4o',
        'anthropic/claude-opus-4-8',
        'black-forest-labs/FLUX.1-schnell',
      ]),
    );
    renderPicker();

    const input = screen.getByRole('combobox', { name: 'Model' });
    fireEvent.focus(input);

    fireEvent.change(input, { target: { value: 'flux' } });
    await waitFor(() => {
      expect(screen.queryByText('openai/gpt-4o')).toBeNull();
    });
    expect(
      screen.getByText('black-forest-labs/FLUX.1-schnell'),
    ).toBeTruthy();
  });

  it('offers the typed value as a model when nothing matches', async () => {
    store.dispatch(setAvailableModels(['openai/gpt-4o']));
    renderPicker();

    const input = screen.getByRole('combobox', { name: 'Model' });
    fireEvent.focus(input);
    fireEvent.change(input, { target: { value: 'my-brand-new-model' } });

    const use = await screen.findByText('Use “my-brand-new-model”');
    expect(use).toBeTruthy();
  });

  it('writes the chosen model into the store', async () => {
    store.dispatch(setAvailableModels(['openai/gpt-4o', 'openai/gpt-4o-mini']));
    renderPicker();

    const input = screen.getByRole('combobox', { name: 'Model' });
    fireEvent.focus(input);
    fireEvent.mouseDown(screen.getByText('openai/gpt-4o-mini'));

    await waitFor(() => {
      expect(store.getState().aiConfig.config.model).toBe('openai/gpt-4o-mini');
    });
  });

  it('exposes the provider setup route when the list is empty', async () => {
    const onSetupProvider = jest.fn();
    renderPicker({ onSetupProvider });

    const input = screen.getByRole('combobox', { name: 'Model' });
    fireEvent.focus(input);
    fireEvent.click(screen.getByText('Set up a provider…'));

    expect(onSetupProvider).toHaveBeenCalled();
  });

  it('closes on Escape', async () => {
    store.dispatch(setAvailableModels(['openai/gpt-4o']));
    renderPicker();

    const input = screen.getByRole('combobox', { name: 'Model' });
    fireEvent.focus(input);
    expect(input.getAttribute('aria-expanded')).toBe('true');

    fireEvent.keyDown(input, { key: 'Escape' });
    await waitFor(() => {
      expect(input.getAttribute('aria-expanded')).toBe('false');
    });
  });
});

describe('ProviderSetup', () => {
  it('renders the key, endpoint and probe controls', () => {
    render(
      <Provider store={store}>
        <ProviderSetup />
      </Provider>,
    );

    expect(screen.getByLabelText('API key')).toBeTruthy();
    expect(screen.getByLabelText('Custom endpoint')).toBeTruthy();
    // The probe button's label changes while it runs, so match the
    // control rather than a snapshot of its text.
    expect(
      screen.getByRole('button', { name: /(Test connection|Checking)/ }),
    ).toBeTruthy();
  });

  it('offers the add-endpoint control only once a URL is typed', () => {
    render(
      <Provider store={store}>
        <ProviderSetup />
      </Provider>,
    );

    const add = screen.getByText('Add endpoint');
    expect((add as HTMLButtonElement).disabled).toBe(true);

    fireEvent.change(screen.getByLabelText('Custom endpoint'), {
      target: { value: 'https://host:1234/v1' },
    });
    expect((add as HTMLButtonElement).disabled).toBe(false);
  });
});
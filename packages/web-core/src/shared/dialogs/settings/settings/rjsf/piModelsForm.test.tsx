import { renderToStaticMarkup } from 'react-dom/server';
import Form from '@rjsf/core';
import validator from '@rjsf/validator-ajv8';
import { describe, expect, it } from 'vitest';
import piSchema from 'shared/schemas/pi.json';
import { settingsRjsfTheme } from './theme';

function renderPiForm(formData: unknown): string {
  return renderToStaticMarkup(
    <Form
      schema={piSchema as never}
      formData={formData}
      validator={validator}
      widgets={settingsRjsfTheme.widgets}
      templates={settingsRjsfTheme.templates}
      fields={settingsRjsfTheme.fields}
    >
      <></>
    </Form>
  );
}

describe('Settings → Agents form for Pi', () => {
  it('renders every configured model as editable id and name inputs', () => {
    const markup = renderPiForm({
      models: [
        { id: 'amazon-bedrock/us.anthropic.claude-opus-5-5', name: 'Opus 5.5' },
        { id: 'openai/gpt-5', name: 'GPT 5' },
      ],
    });

    expect(markup).toContain(
      'value="amazon-bedrock/us.anthropic.claude-opus-5-5"'
    );
    expect(markup).toContain('value="Opus 5.5"');
    expect(markup).toContain('value="openai/gpt-5"');
    expect(markup).toContain('value="GPT 5"');
  });

  it('offers an add button and one remove button per model', () => {
    const markup = renderPiForm({
      models: [{ id: 'openai/gpt-5', name: 'GPT 5' }],
    });

    expect(markup).toContain('buttons.addItem');
    expect(markup.match(/title="Remove item"/g)).toHaveLength(1);
  });
});

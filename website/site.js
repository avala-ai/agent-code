'use strict';

const installCommands = {
  npm: 'npm install -g @avala-ai/agent-code',
  Homebrew: 'brew install avala-ai/tap/agent-code',
  Cargo: 'cargo install agent-code'
};

for (const installer of document.querySelectorAll('.installer')) {
  const buttons = installer.querySelectorAll('[data-install]');
  for (const button of buttons) {
    button.addEventListener('click', () => {
      for (const item of buttons) item.setAttribute('aria-pressed', String(item === button));
      installer.querySelector('[data-command]').textContent = installCommands[button.dataset.install];
      installer.querySelector('[data-copy-status]').textContent = '';
    });
  }
}

async function copyText(value) {
  if (navigator.clipboard && window.isSecureContext) {
    await navigator.clipboard.writeText(value);
    return;
  }
  const field = document.createElement('textarea');
  field.value = value;
  field.className = 'sr';
  document.body.append(field);
  const previous = document.activeElement;
  field.select();
  const copied = document.execCommand('copy');
  field.remove();
  previous?.focus({preventScroll: true});
  if (!copied) throw new Error('Clipboard unavailable');
}

for (const button of document.querySelectorAll('[data-copy]')) {
  let reset;
  button.addEventListener('click', async () => {
    const area = button.closest('.installer, .snippet');
    const source = area.querySelector('code');
    const label = button.querySelector('span');
    const status = area.querySelector('[data-copy-status]');
    try {
      await copyText(source.textContent);
      status.textContent = 'Command copied.';
      label.textContent = 'Copied';
      button.setAttribute('aria-label', 'Command copied');
      clearTimeout(reset);
      reset = setTimeout(() => {
        label.textContent = 'Copy';
        button.setAttribute('aria-label', 'Copy command');
      }, 1700);
    } catch {
      const range = document.createRange();
      range.selectNodeContents(source);
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      label.textContent = 'Selected';
      status.textContent = 'Command selected. Use your keyboard to copy.';
    }
  });
}

for (const demo of document.querySelectorAll('.demo')) {
  const buttons = demo.querySelectorAll('[data-example]');
  const panels = demo.querySelectorAll('[data-panel]');
  for (const button of buttons) {
    button.addEventListener('click', () => {
      for (const item of buttons) item.setAttribute('aria-pressed', String(item === button));
      for (const panel of panels) panel.hidden = panel.dataset.panel !== button.dataset.example;
    });
  }
}

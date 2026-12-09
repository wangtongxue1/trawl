/* 统一对话框管理器：栈式、焦点陷阱、Esc/Enter/遮罩一致关闭。 */
(function () {
  'use strict';

  const stack = [];

  const FOCUSABLE = 'button:not([disabled]),input:not([disabled]),select:not([disabled]),textarea:not([disabled]),a[href],[tabindex]:not([tabindex="-1"])';

  function current() {
    return stack[stack.length - 1] || null;
  }

  function trap(event) {
    const item = current();
    if (!item) return;
    if (event.defaultPrevented) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      item.finish(item.cancelValue);
      return;
    }
    if (event.key === 'Enter' && !item.propagateEnter) {
      const target = event.target;
      if (target && target.tagName === 'TEXTAREA') return;
      event.preventDefault();
      event.stopPropagation();
      item.finish(item.input ? item.input.value : item.okValue);
      return;
    }
    if (event.key !== 'Tab') return;
    const nodes = [...item.dialog.querySelectorAll(FOCUSABLE)].filter((node) => node.offsetParent !== null || node === document.activeElement);
    if (!nodes.length) return;
    const first = nodes[0];
    const last = nodes[nodes.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  }

  function open(options) {
    const config = Object.assign({
      rootId: 'ask-mask',
      dialogId: 'ask-dialog',
      titleId: 'ask-title',
      messageId: 'ask-msg',
      inputId: 'ask-input',
      okId: 'ask-ok',
      cancelId: 'ask-cancel',
      title: '确认',
      message: '',
      okText: '确定',
      cancelText: '取消',
      input: false,
      value: '',
      placeholder: '',
      okValue: true,
      cancelValue: false,
      hideCancel: false,
      danger: false,
      focus: 'input',
      propagateEnter: false,
    }, options || {});

    const root = document.getElementById(config.rootId);
    const dialog = document.getElementById(config.dialogId);
    if (!root || !dialog) {
      return Promise.resolve(config.cancelValue);
    }
    const title = document.getElementById(config.titleId);
    const message = document.getElementById(config.messageId);
    const input = document.getElementById(config.inputId);
    const ok = document.getElementById(config.okId);
    const cancel = document.getElementById(config.cancelId);

    return new Promise((resolve) => {
      const item = {
        root,
        dialog,
        input: config.input ? input : null,
        okValue: config.okValue,
        cancelValue: config.cancelValue,
        propagateEnter: config.propagateEnter,
        restore: document.activeElement,
        finished: false,
        finish(value) {
          if (item.finished) return;
          item.finished = true;
          root.classList.add('hidden');
          root.style.display = '';
          if (ok) ok.onclick = null;
          if (cancel) cancel.onclick = null;
          root.onmousedown = null;
          root.onclick = null;
          if (item.input) item.input.onkeydown = null;
          const position = stack.indexOf(item);
          if (position >= 0) stack.splice(position, 1);
          if (stack.length) {
            document.addEventListener('keydown', trap, true);
          } else {
            document.removeEventListener('keydown', trap, true);
          }
          const previous = current();
          if (previous) {
            previous.restore?.focus?.();
          } else {
            item.restore?.focus?.();
          }
          resolve(value);
        },
      };

      if (title) title.textContent = config.title || '';
      if (message) {
        message.textContent = config.message || '';
        message.style.display = config.message ? '' : 'none';
      }
      if (input) {
        input.classList.toggle('hidden', !config.input);
        input.style.display = config.input ? '' : 'none';
        input.value = config.value || '';
        input.placeholder = config.placeholder || '';
        input.onkeydown = null;
      }
      if (ok) ok.textContent = config.okText || '确定';
      if (cancel) {
        cancel.textContent = config.cancelText || '取消';
        cancel.style.display = config.hideCancel ? 'none' : '';
      }
      if (ok) ok.classList.toggle('danger', !!config.danger);
      dialog.setAttribute('role', 'dialog');
      dialog.setAttribute('aria-modal', 'true');
      if (title && title.id) dialog.setAttribute('aria-labelledby', title.id);
      root.classList.remove('hidden');
      root.style.display = 'flex';

      if (ok) ok.onclick = () => item.finish(item.input ? item.input.value : item.okValue);
      if (cancel) cancel.onclick = () => item.finish(item.cancelValue);
      const outside = (event) => {
        if (event.target === root) item.finish(item.cancelValue);
      };
      root.onmousedown = outside;
      root.onclick = outside;
      if (stack.length) {
        document.removeEventListener('keydown', trap, true);
      }
      stack.push(item);
      document.addEventListener('keydown', trap, true);
      setTimeout(() => {
        if (item.finished) return;
        const target = config.focus === 'input' && item.input ? item.input
          : config.focus === 'cancel' && cancel ? cancel
          : ok || item.input || dialog;
        target.focus();
        if (item.input && config.focus === 'input') item.input.select();
      }, 0);
    });
  }

  window.DialogHost = {
    open,
    confirm(message, title, okText) {
      return open({ title: title || '确认', message: message || '', okText: okText || '确定', okValue: true, cancelValue: false });
    },
    prompt(title, value, message) {
      return open({ title: title || '输入', message: message || '', input: true, value: value || '', okText: '确定', okValue: null, cancelValue: null });
    },
    closeAll() {
      while (stack.length) current().finish(current().cancelValue);
    },
    closeCurrent(value) {
      const item = current();
      if (item) item.finish(value === undefined ? item.cancelValue : value);
    },
    get depth() {
      return stack.length;
    },
  };
})();

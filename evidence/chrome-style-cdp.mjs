const action = process.argv[2] || 'list';
const output = process.argv[3];
const expression = process.argv[4] || '1';
const endpoint = process.argv[5] || 'http://127.0.0.1:9227';
const targetFilter = process.argv[6] || '';
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function connect(url) {
  const socket = new WebSocket(url);
  await new Promise((resolve, reject) => {
    socket.onopen = resolve;
    socket.onerror = reject;
  });
  let nextId = 0;
  const pending = new Map();
  socket.onmessage = (event) => {
    const message = JSON.parse(event.data);
    const resolve = pending.get(message.id);
    if (!resolve) return;
    pending.delete(message.id);
    resolve(message);
  };
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = ++nextId;
    pending.set(id, resolve);
    socket.send(JSON.stringify({ id, method, params }));
    setTimeout(() => {
      if (pending.delete(id)) reject(new Error(`${method} timed out`));
    }, 15000);
  });
  return { socket, send };
}

async function findTarget(include, exclude = []) {
  for (let attempt = 0; attempt < 60; attempt += 1) {
    const targets = await fetch(`${endpoint}/json/list`).then((response) => response.json());
    const target = targets.find((item) => item.type === 'page'
      && (item.url || '').includes(include)
      && !exclude.some((text) => (item.url || '').includes(text)));
    if (target) return target;
    await delay(250);
  }
  throw new Error(`CDP target not found: ${include}`);
}

async function evaluate(client, expr) {
  const result = await client.send('Runtime.evaluate', {
    expression: `(() => { ${expr} })()`,
    awaitPromise: true,
    returnByValue: true,
  });
  if (result.result?.exceptionDetails) {
    throw new Error(JSON.stringify(result.result.exceptionDetails));
  }
  return result.result?.result?.value ?? null;
}

async function capture(client, path) {
  await delay(300);
  const shot = await client.send('Page.captureScreenshot', {
    format: 'png',
    captureBeyondViewport: false,
  });
  if (!shot.result?.data) throw new Error(JSON.stringify(shot.error || shot));
  const fs = await import('node:fs');
  fs.writeFileSync(path, Buffer.from(shot.result.data, 'base64'));
  return path;
}

async function main() {
  if (action === 'list') {
    const targets = await fetch(`${endpoint}/json/list`).then((response) => response.json());
    console.log(JSON.stringify(targets.map((item) => ({
      title: item.title, type: item.type, url: item.url,
      webSocketDebuggerUrl: item.webSocketDebuggerUrl,
    })), null, 2));
    return;
  }

  const resolvedTarget = targetFilter
    || (action === 'ui' ? 'index.html'
      : action === 'ctx' || action === 'key' ? 'ctxmenu.html'
      : action === 'quickbar' ? 'quickbar.html'
      : action === 'tablist' ? 'tablist.html'
      : action === 'overlay' || action === 'bookmarks' ? 'overlay.html'
      : action);
  const target = await findTarget(
    resolvedTarget,
    action === 'ui' ? ['tablist.html', 'overlay.html', 'ctxmenu.html', 'quickbar.html'] : [],
  );
  const client = await connect(target.webSocketDebuggerUrl);
  try {
    if (action === 'key') {
      await client.send('Input.dispatchKeyEvent', {
        type: 'rawKeyDown',
        key: 'Escape',
        code: 'Escape',
        windowsVirtualKeyCode: 27,
        nativeVirtualKeyCode: 27,
      });
      await client.send('Input.dispatchKeyEvent', {
        type: 'keyUp',
        key: 'Escape',
        code: 'Escape',
        windowsVirtualKeyCode: 27,
        nativeVirtualKeyCode: 27,
      });
      const value = await evaluate(client, expression);
      if (value !== null) console.log(JSON.stringify(value, null, 2));
      if (output) console.log(`saved ${await capture(client, output)}`);
      return;
    }
    const value = await evaluate(client, expression);
    if (value !== null) console.log(JSON.stringify(value, null, 2));
    if (output) console.log(`saved ${await capture(client, output)}`);
  } finally {
    client.socket.close();
  }
}

main().catch((error) => {
  console.error(error.stack || error.message);
  process.exit(1);
});

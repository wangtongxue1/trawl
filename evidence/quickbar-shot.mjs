const output = process.argv[2];
const expression = process.argv[3] || '1';
const endpoint = process.argv[4] || 'http://127.0.0.1:9226';
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

for (let attempt = 0; attempt < 20; attempt += 1) {
  try {
    const targets = await fetch(`${endpoint}/json/list`).then((response) => response.json());
    const target = targets.find((item) => item.type === 'page' && ((item.url || '').includes('quickbar.html') || (item.url || '').includes('quickbar-preview.html')));
    if (!target) throw new Error('CDP target not found');
    const socket = new WebSocket(target.webSocketDebuggerUrl);
    let id = 0;
    const pending = new Map();
    socket.onmessage = (event) => {
      const message = JSON.parse(event.data);
      const resolve = pending.get(message.id);
      if (!resolve) return;
      pending.delete(message.id);
      resolve(message);
    };
    const send = (method, params = {}) => new Promise((resolve) => {
      const current = ++id;
      pending.set(current, resolve);
      socket.send(JSON.stringify({ id: current, method, params }));
    });
    await new Promise((resolve, reject) => {
      socket.onopen = resolve;
      socket.onerror = reject;
    });
    const evaluated = await send('Runtime.evaluate', { expression: `(() => { ${expression} })()`, awaitPromise: true, returnByValue: true });
    if (evaluated.result?.exceptionDetails) throw new Error(JSON.stringify(evaluated.result.exceptionDetails));
    console.log(JSON.stringify(evaluated.result?.result?.value ?? null));
    await delay(150);
    const shot = await send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false });
    if (!shot.result?.data) throw new Error(JSON.stringify(shot.error || shot));
    await import('node:fs').then((fs) => fs.writeFileSync(output, Buffer.from(shot.result.data, 'base64')));
    console.log(`saved ${output}`);
    socket.close();
    process.exit(0);
  } catch (error) {
    if (attempt === 19) {
      console.error(error.stack || error.message);
      process.exit(1);
    }
    await delay(250);
  }
}

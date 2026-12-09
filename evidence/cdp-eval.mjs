const expression = process.argv[2] || '1';
const endpoint = process.argv[3] || 'http://127.0.0.1:9224';
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

for (let attempt = 0; attempt < 20; attempt += 1) {
  try {
    const targets = await fetch(`${endpoint}/json/list`).then((response) => response.json());
    const target = targets.find((item) => (item.title || '').includes('UI 回归可视化验证') && item.type === 'page');
    if (!target) throw new Error('CDP target not found');
    const socket = new WebSocket(target.webSocketDebuggerUrl);
    const result = await new Promise((resolve, reject) => {
      const timeout = setTimeout(() => reject(new Error('CDP evaluation timed out')), 10000);
      socket.onerror = reject;
      socket.onmessage = (event) => {
        const message = JSON.parse(event.data);
        if (message.id === 1) {
          clearTimeout(timeout);
          resolve(message);
          socket.close();
        }
      };
      socket.onopen = () => socket.send(JSON.stringify({
        id: 1,
        method: 'Runtime.evaluate',
        params: { expression: `(() => { ${expression} })()`, awaitPromise: true, returnByValue: true },
      }));
    });
    console.log(JSON.stringify(result.result?.result?.value ?? result, null, 2));
    process.exit(0);
  } catch (error) {
    if (attempt === 19) {
      console.error(error.stack || error.message);
      process.exit(1);
    }
    await delay(250);
  }
}

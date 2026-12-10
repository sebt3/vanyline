// Essai jetable : VS Code démarre-t-il réellement derrière le relais /vscode/ ?
// Usage : node browser.js <url> <dossier-workspace> <capture.png>
const fs = require("node:fs");
const { chromium } = require("playwright");

const [url, workspace, shot] = process.argv.slice(2);

(async () => {
  const browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  const failures = [];
  const sockets = [];
  page.on("response", (r) => r.status() >= 400 && failures.push(`${r.status()} ${r.url()}`));
  page.on("websocket", (ws) => sockets.push(ws.url()));

  await page.goto(`${url}/?folder=${workspace}`);
  await page.waitForSelector(".monaco-workbench", { timeout: 60000 });
  await page.getByRole("treeitem", { name: /main\.rs/ }).waitFor({ timeout: 30000 });
  console.log("workbench et explorateur : OK");

  // Terminal intégré : la preuve est un fichier écrit par le shell.
  await page.getByRole("treeitem", { name: /main\.rs/ }).click();
  await page.keyboard.press("F1");
  await page.keyboard.type("Terminal: Create New Terminal");
  await page.waitForTimeout(1000);
  await page.keyboard.press("Enter");
  await page.waitForSelector(".terminal.xterm", { timeout: 30000 });
  await page.waitForTimeout(3000);
  await page.keyboard.type("echo ok > depuis-vscode.txt\n");
  await page.waitForTimeout(3000);
  const written = fs.existsSync(`${workspace}/depuis-vscode.txt`);
  console.log(`terminal : ${written ? "OK" : "ÉCHEC"}`);

  await page.screenshot({ path: shot });
  console.log(`websockets : ${sockets.length}`);
  console.log(`réponses >= 400 :\n  ${failures.join("\n  ") || "aucune"}`);
  await browser.close();
})().catch((e) => {
  console.error(e.message);
  process.exit(1);
});

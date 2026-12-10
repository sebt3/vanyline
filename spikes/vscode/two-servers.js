// Essai jetable (OI-1) : deux code-server en marche, même home. Chacun ouvre son éditeur,
// puis l'un bascule la minimap (écrit les réglages utilisateur), puis l'autre.
// Usage : node two-servers.js <urlA> <wsA> <settingsA> <urlB> <wsB> <settingsB>
const fs = require("node:fs");
const { chromium } = require("playwright");

const [urlA, wsA, setA, urlB, wsB, setB] = process.argv.slice(2);

const read = (p) => (fs.existsSync(p) ? fs.readFileSync(p, "utf8").replace(/\s+/g, " ") : "<absent>");
const kind = (p) => (fs.existsSync(p) && fs.lstatSync(p).isSymbolicLink() ? "lien" : "fichier");

async function open(browser, url, ws) {
  const page = await (await browser.newContext({ viewport: { width: 1280, height: 800 } })).newPage();
  await page.goto(`${url}/?folder=${ws}`);
  await page.getByRole("treeitem", { name: /main\.rs/ }).click({ timeout: 60000 });
  return page;
}

async function command(page, name) {
  await page.keyboard.press("F1");
  await page.keyboard.type(name);
  await page.waitForTimeout(1000);
  await page.keyboard.press("Enter");
  await page.waitForTimeout(4000);
}

(async () => {
  const browser = await chromium.launch();
  const a = await open(browser, urlA, wsA);
  const b = await open(browser, urlB, wsB);
  console.log("les deux éditeurs sont ouverts");
  for (const [who, page] of [["A", a], ["B", b], ["A", a]]) {
    await command(page, "View: Toggle Minimap");
    console.log(`après bascule dans ${who} :`);
    console.log(`  vu par A (${kind(setA)}) ${read(setA)}`);
    console.log(`  vu par B (${kind(setB)}) ${read(setB)}`);
  }
  await browser.close();
})().catch((e) => {
  console.error(e.message.split("\n")[0]);
  process.exit(1);
});

import { createApiClient } from './client';

const client = createApiClient();

/** Erreur levée quand le navigateur refuse d'ouvrir l'onglet (bloqueur de
 *  fenêtres surgissantes). Son message est affichable tel quel. */
export class PopupBlocked extends Error {
  constructor() {
    super(
      "Le navigateur a bloqué l'ouverture de l'onglet. Autorisez les fenêtres surgissantes pour ce site.",
    );
    this.name = 'PopupBlocked';
  }
}

/** Ouvre `sandboxName` dans VS Code dans un nouvel onglet : ticket frais miné
 *  auprès de l'app (`POST /api/sandboxes/{name}/ws-ticket`), puis navigation
 *  de l'onglet vers `https://{wsHost}/vscode/?ticket=…` (vscode.sdd).
 *
 *  L'onglet vide est ouvert AVANT tout `await` — ouvert après la réponse du
 *  ticket, il serait bloqué comme fenêtre surgissante. Le ticket et l'URL qui
 *  le porte ne sont ni journalisés ni conservés ; la seule interaction avec
 *  l'onglet est sa navigation (jamais `fetch` ni WebSocket vers la sandbox). */
export async function openInVsCode(sandboxName: string): Promise<void> {
  const tab = window.open('about:blank', '_blank');
  if (tab === null) {
    throw new PopupBlocked();
  }
  // Lien vers la page d'origine coupé : l'onglet va sur une autre origine,
  // qui exécute des extensions tierces.
  tab.opener = null;
  try {
    const { ticket, wsHost } = await client.post<{ ticket: string; wsHost: string }>(
      `/api/sandboxes/${encodeURIComponent(sandboxName)}/ws-ticket`,
    );
    tab.location.replace(`https://${wsHost}/vscode/?ticket=${encodeURIComponent(ticket)}`);
  } catch (err) {
    // Échec du ticket : l'onglet ouvert en pure est fermé, l'erreur est
    // relancée telle quelle (`ApiError` de l'app).
    tab.close();
    throw err;
  }
}
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from './client';
import { PopupBlocked, openInVsCode } from './vscode';

/** Onglet factice rendu par `window.open` stubbé : `opener` initialise comme
 *  le fait le navigateur (la page d'origine), `close` et `location.replace`
 *  enregistrent les effets. */
interface FakeTab {
  opener: unknown;
  close: ReturnType<typeof vi.fn>;
  location: { replace: ReturnType<typeof vi.fn> };
}

function fakeTab(): FakeTab {
  return {
    opener: window,
    close: vi.fn(),
    location: { replace: vi.fn() },
  };
}

function jsonResponse(body: unknown, status = 200) {
  return {
    ok: status < 400,
    status,
    headers: new Map([['content-type', 'application/json']]),
    json: () => Promise.resolve(body),
  } as unknown as Response;
}

let fetchSpy: ReturnType<typeof vi.spyOn>;
let openSpy: ReturnType<typeof vi.spyOn>;

beforeEach(() => {
  fetchSpy = vi.spyOn(globalThis, 'fetch');
  openSpy = vi.spyOn(window, 'open');
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe('openInVsCode', () => {
  it('ouverture_avec_un_ticket_frais', async () => {
    const tab = fakeTab();
    openSpy.mockReturnValue(tab as unknown as Window);
    fetchSpy.mockResolvedValue(
      jsonResponse({ ticket: 't1', wsHost: 's1.sandboxes.app.example.com' }),
    );

    await openInVsCode('s1');

    // Onglet vide ouvert AVANT le ticket, sans `noopener` (sinon `null` et
    // l'onglet ne pourrait plus être dirigé).
    expect(openSpy).toHaveBeenCalledWith('about:blank', '_blank');
    // Lien vers la page d'origine coupé (l'onglet va sur une autre origine).
    expect(tab.opener).toBeNull();
    // Dirigé sur la sandbox, ticket neuf dans l'URL.
    expect(tab.location.replace).toHaveBeenCalledWith(
      'https://s1.sandboxes.app.example.com/vscode/?ticket=t1',
    );
    // Le ticket vient de l'app, en POST, un par appel — jamais de la sandbox.
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    expect(fetchSpy.mock.calls[0][0]).toBe('/api/sandboxes/s1/ws-ticket');
    expect((fetchSpy.mock.calls[0][1] as RequestInit).method).toBe('POST');
  });

  it('onglet_ouvert_avant_la_reponse', async () => {
    const tab = fakeTab();
    openSpy.mockReturnValue(tab as unknown as Window);
    // Réponse jamais arrivée : l'appelant attend, l'onglet doit déjà être ouvert.
    fetchSpy.mockImplementation(() => new Promise<Response>(() => {}));

    const pending = openInVsCode('s1');
    pending.catch(() => {
      // Le test ne résout pas la promesse (fetch en attente) ; ce catch ne
      // fait que couvrir une levée précoce, vérifiée par les assertions.
    });

    // `window.open` a déjà été appelé — l'ouverture précède tout `await`,
    // sinon le navigateur classerait l'onglet en fenêtre surgissante.
    expect(openSpy).toHaveBeenCalledTimes(1);
    expect(tab.location.replace).not.toHaveBeenCalled();
  });

  it('fenetre_bloquee', async () => {
    // Le navigateur refuse d'ouvrir l'onglet.
    openSpy.mockReturnValue(null);

    const err = await openInVsCode('s1').catch((e: unknown) => e);

    expect(err).toBeInstanceOf(PopupBlocked);
    expect((err as Error).message).toBe(
      "Le navigateur a bloqué l'ouverture de l'onglet. Autorisez les fenêtres surgissantes pour ce site.",
    );
    // Aucun ticket n'est demandé.
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it('ticket_refuse', async () => {
    const tab = fakeTab();
    openSpy.mockReturnValue(tab as unknown as Window);
    fetchSpy.mockResolvedValue(
      jsonResponse({ error: 'VNL-SBX-001: sandbox has no public endpoint (owner has no application_ref)' }, 409),
    );

    const err = await openInVsCode('s1').catch((e: unknown) => e);

    // L'erreur de l'app est relancée telle quelle.
    expect(err).toBeInstanceOf(ApiError);
    expect((err as ApiError).status).toBe(409);
    expect((err as ApiError).code).toBe('VNL-SBX-001');
    // L'onglet ouvert en pure est fermé, jamais dirigé.
    expect(tab.close).toHaveBeenCalledTimes(1);
    expect(tab.location.replace).not.toHaveBeenCalled();
  });

  it('le nom de la sandbox est encodé dans l\'URL du ticket', async () => {
    const tab = fakeTab();
    openSpy.mockReturnValue(tab as unknown as Window);
    fetchSpy.mockResolvedValue(jsonResponse({ ticket: 't1', wsHost: 'h.example.com' }));

    await openInVsCode('sb c/d');

    expect(fetchSpy.mock.calls[0][0]).toBe('/api/sandboxes/sb%20c%2Fd/ws-ticket');
    expect(tab.location.replace).toHaveBeenCalledWith(
      'https://h.example.com/vscode/?ticket=t1',
    );
  });
});
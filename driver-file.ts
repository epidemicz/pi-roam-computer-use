// The driver's file on the Pi's server: the release `driver.json` pins, downloaded once from the plugin's repository,
// checked against its SHA-256 before anything uses it and kept in the plugin's data folder. Never another version, never
// "latest". For development an environment variable names a local file in its place (`MAC_CU_DRIVER_MACOS`).

import { createHash } from "node:crypto";
import { mkdir, readdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { messages } from "./messages.ts";
import { SaidError } from "./said-error.ts";
import type { SystemName } from "./systems.ts";

/** A driver as `driver.json` pins it: its release's tag, its file there and the file's SHA-256. */
export type DriverPin = { readonly version: string; readonly asset: string; readonly sha256: string };

/** Where releases are downloaded from: `<base>/<tag>/<asset>`. */
const RELEASES = "https://github.com/epidemicz/pi-roam-computer-use/releases/download";

/** A driver is well below this; more is not one. */
const DRIVER_MAX = 20 << 20;

/** How long a download may take. */
const DOWNLOAD_MS = 60_000;

/** How old a download cut off halfway is before it goes: until then it may be another one under way. */
const CUT_OFF_MS = 24 * 60 * 60_000;

/** A driver ready to be copied: its hash and its bytes. `local`: a file named for development, checked by nobody. */
export type DriverFile = { readonly sha256: string; readonly bytes: Uint8Array; readonly local?: string };

/** The bytes' SHA-256 in hex. */
export function sha256(bytes: Uint8Array): string {
	return createHash("sha256").update(bytes).digest("hex");
}

/** The drivers' files of one server. */
export class DriverFiles {
	readonly #folder: string;
	readonly #pins: Readonly<Record<SystemName, DriverPin>>;
	readonly #releases: string;
	/** Downloads under way, by hash: first uses at once share one. */
	readonly #loading = new Map<string, Promise<Uint8Array>>();

	/** Keeps files in `folder`; `releases` is another address in tests. */
	constructor(folder: string, pins: Readonly<Record<SystemName, DriverPin>>, releases = RELEASES) {
		this.#folder = folder;
		this.#pins = pins;
		this.#releases = releases;
	}

	/** What the driver of `system` is checked by: the hash pinned, or a local file's own. */
	async expected(system: SystemName): Promise<{ readonly sha256: string; readonly local?: string }> {
		const local = localDriver(system);
		return local === undefined ? pinned(this.#pins[system]) : { sha256: sha256(await readFile(local)), local };
	}

	/** The driver of `system` whole: the local one, the kept one, or downloaded now; `signal` ends the download. */
	async file(system: SystemName, signal?: AbortSignal): Promise<DriverFile> {
		const local = localDriver(system);
		if (local !== undefined) {
			const bytes = await readFile(local);
			return { sha256: sha256(bytes), bytes, local };
		}
		const pin = pinned(this.#pins[system]);
		const loading = this.#loading.get(pin.sha256) ?? this.#load(pin, signal);
		this.#loading.set(pin.sha256, loading);
		try {
			return { sha256: pin.sha256, bytes: await loading };
		} finally {
			this.#loading.delete(pin.sha256);
		}
	}

	/** Whether file `name` of the folder is needed: a driver pinned now, or one on its way. */
	async #needed(name: string): Promise<boolean> {
		const kept = Object.values(this.#pins).map(fileOf);
		if (kept.includes(name)) return true;
		if (!kept.some((file) => name.startsWith(`${file}.`))) return false;
		const about = await stat(join(this.#folder, name)).catch(() => undefined);
		return about !== undefined && Date.now() - about.mtimeMs < CUT_OFF_MS;
	}

	async #load(pin: DriverPin, signal?: AbortSignal): Promise<Uint8Array> {
		const kept = join(this.#folder, fileOf(pin));
		const known = await readFile(kept).catch(() => undefined);
		if (known !== undefined) {
			if (sha256(known) === pin.sha256) return known;
			await rm(kept, { force: true });
		}
		const bytes = await download(`${this.#releases}/${pin.version}/${pin.asset}`, signal);
		const hash = sha256(bytes);
		if (hash !== pin.sha256) {
			throw new SaidError(
				`the driver ${pin.version} downloaded from GitHub is not the one this plugin was made for (SHA-256 ${hash}, ` +
					`expected ${pin.sha256}). It was thrown away; report it to the plugin's repository`,
				messages.message("wrongDownload"),
			);
		}
		await mkdir(this.#folder, { recursive: true });
		const part = `${kept}.${crypto.randomUUID()}`;
		await writeFile(part, bytes);
		await rename(part, kept);
		// The drivers of versions before, and downloads cut off halfway.
		for (const name of await readdir(this.#folder)) {
			if (!(await this.#needed(name))) await rm(join(this.#folder, name), { force: true });
		}
		return bytes;
	}
}

/** The name a pinned driver is kept under. */
function fileOf(pin: DriverPin): string {
	return `${pin.asset}-${pin.sha256}`;
}

/** The local driver a developer names for `system`, if any. */
function localDriver(system: SystemName): string | undefined {
	return process.env[`MAC_CU_DRIVER_${system.toUpperCase()}`] || undefined;
}

/** `pin`, refused while it names no hash: nothing unchecked runs. */
function pinned(pin: DriverPin): DriverPin {
	if (/^[0-9a-f]{64}$/.test(pin.sha256)) return pin;
	throw new SaidError(
		`driver.json names no SHA-256 for ${pin.version}: this version of the plugin has no released driver`,
		messages.message("notReleased"),
	);
}

/** Why there is no download, for whoever can do something about it. */
function noDownload(why: string): SaidError {
	const fix = "The Pi's server needs to reach github.com once; try again, or check its network";
	return new SaidError(`the driver could not be downloaded (${why}). ${fix}`, messages.message("noDownload", why));
}

/** The file at `url`, bounded in size and time, for as long as `signal` lets it. */
async function download(url: string, signal?: AbortSignal): Promise<Uint8Array> {
	const ends = [AbortSignal.timeout(DOWNLOAD_MS), ...(signal === undefined ? [] : [signal])];
	let response: Response;
	try {
		response = await fetch(url, { signal: AbortSignal.any(ends) });
	} catch (error) {
		throw noDownload(reasonOf(error));
	}
	if (!response.ok || response.body === null) {
		await response.body?.cancel();
		throw noDownload(`${url} answered ${response.status}`);
	}
	const chunks: Uint8Array[] = [];
	let size = 0;
	try {
		for await (const chunk of response.body) {
			size += chunk.length;
			if (size > DRIVER_MAX) throw new Error("it is far too large");
			chunks.push(chunk);
		}
	} catch (error) {
		throw noDownload(reasonOf(error));
	}
	return Buffer.concat(chunks);
}

/** Why a request failed: `fetch` keeps it in the cause. */
function reasonOf(error: unknown): string {
	if (!(error instanceof Error)) return String(error);
	return error.cause instanceof Error ? error.cause.message : error.message;
}

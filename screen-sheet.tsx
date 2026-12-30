// What a remote desktop can do besides showing itself, behind the one button over the picture: how it stands and who is there,
// another display, how fingers work, its size, how fast it comes, and its end for everyone.

import { Button, IconButton } from "@earendil-works/elanor-react";
import {
	ActionRow,
	CloseIcon,
	InfoIcon,
	MoreHorizIcon,
	OpenInFullIcon,
	PickerShell,
	PickRow,
	RowList,
	SwitchRow,
	useMessages,
	ValueRow,
} from "@earendil-works/pi-roam/v1/web";
import { type RefObject, useEffect, useState } from "react";
import { FingerTrace } from "./finger-trace.ts";
import { messages } from "./messages.ts";
import styles from "./screen.module.css";
import type { EncodingMode, Measured, ScreenSession, ScreenState } from "./screen-session.ts";

export type SheetProps = {
	readonly state: ScreenState;
	readonly mayUse: boolean;
	readonly session: RefObject<ScreenSession | undefined>;
	readonly stage: () => HTMLElement | null;
	readonly isTrackpad: boolean;
	readonly encoding: EncodingMode;
	readonly onEncoding: (encoding: EncodingMode) => void;
	readonly onTrackpad: (isOn: boolean) => void;
	/** Fills the pane's height with the picture, or shows all of it again. */
	readonly onFit: () => void;
	readonly isFitted: () => boolean;
	readonly onDisplay: (display: number, label: string) => void;
	readonly onClose: () => void;
};

/** The button and what it opens: a popover on a wide page, a sheet on a phone. */
export function ScreenSheet(props: SheetProps) {
	const { t } = useMessages(messages);
	return (
		<PickerShell
			align="end"
			data={{ "data-screen-sheet": "" }}
			title={t("screenTitle")}
			trigger={
				<IconButton
					aria-label={t("more")}
					className={styles.float}
					data-screen-more=""
					density="default"
					hierarchy="secondary"
				>
					<MoreHorizIcon />
				</IconButton>
			}
		>
			{(close) => <Rows {...props} close={close} />}
		</PickerShell>
	);
}

function Rows({
	state,
	mayUse,
	session,
	stage,
	isTrackpad,
	encoding,
	onEncoding,
	onTrackpad,
	onFit,
	isFitted,
	onDisplay,
	onClose,
	close,
}: SheetProps & { readonly close: () => void }) {
	const { t } = useMessages(messages);
	const isTouch = matchMedia("(any-pointer: coarse)").matches;
	const { displays } = state;
	const shown = state.display ?? displays.find(({ main }) => main)?.display;
	const names = state.people.map(({ name, controls }) => (controls ? t("controlsToo", name) : name));
	return (
		<RowList>
			<ValueRow
				Icon={InfoIcon}
				data={{ "data-screen-people": "" }}
				description={names.length === 0 ? undefined : t("alsoHere", names.join(", "))}
				label={t(state.controls ? "controlling" : mayUse ? "clickToUse" : "watchOnly")}
			/>
			{displays.length < 2 || shown === undefined ? null : (
				<PickRow
					label={t("display")}
					onPick={(value) => {
						const at = displays.findIndex(({ display }) => String(display) === value);
						onDisplay(displays[at]!.main ? 0 : displays[at]!.display, displays[at]!.main ? "" : String(at + 1));
						close();
					}}
					options={displays.map(({ display, name }, at) => ({
						value: String(display),
						label: `${at + 1} · ${name}`,
					}))}
					value={String(shown)}
				/>
			)}
			<PickRow
				data={{ "data-screen-encoding": "" }}
				label={t("encoding")}
				options={[
					{ value: "auto", label: t("encodingAuto") },
					{ value: "hardware", label: t("encodingHardware") },
					{ value: "software", label: t("encodingSoftware") },
				]}
				value={encoding}
				onPick={onEncoding}
			/>
			{isTouch && mayUse ? (
				<SwitchRow
					checked={isTrackpad}
					data={{ "data-screen-trackpad": "" }}
					description={t("trackpadLine")}
					label={t("trackpad")}
					onChange={onTrackpad}
				/>
			) : null}
			<ActionRow
				Icon={OpenInFullIcon}
				data={{ "data-screen-fit": "" }}
				label={t(isFitted() ? "fitWhole" : "fitHeight")}
				onChoose={() => {
					onFit();
					close();
				}}
				plain
			/>
			<Speed session={session} />
			{isTouch ? <Fingers close={close} stage={stage} /> : null}
			{mayUse ? (
				<ActionRow
					Icon={CloseIcon}
					danger
					data={{ "data-screen-close": "" }}
					label={t("closeForAll")}
					onChoose={() => {
						close();
						onClose();
					}}
				/>
			) : null}
		</RowList>
	);
}

/** How often it is counted anew. */
const EVERY_MS = 1000;

/** How the pictures come, in numbers alone: they read the same in every language. */
function Speed({ session }: { readonly session: SheetProps["session"] }) {
	const { t } = useMessages(messages);
	const [measured, setMeasured] = useState<Measured>();
	useEffect(() => {
		const timer = setInterval(() => {
			// Not connected: the last numbers stand.
			void session.current?.measured().then(setMeasured, () => {});
		}, EVERY_MS);
		return () => clearInterval(timer);
	}, [session]);
	return (
		<ValueRow
			data={{ "data-screen-speed": "" }}
			description={measured === undefined ? "…" : lineOf(measured)}
			label={t("speed")}
		/>
	);
}

function lineOf({ pictures, bytes, answerMs, delay, size }: Measured): string {
	const megabits = (bytes * 8) / 1e6 / (EVERY_MS / 1000);
	const pixels = size === undefined ? "–" : `${size.width}×${size.height}`;
	const late = delay === undefined ? "–" : `${Math.round(delay.half)} (${Math.round(delay.worst)}) ms`;
	return `${late} · ${pictures}/s · ${megabits.toFixed(1)} Mbit/s · ↔ ${Math.round(answerMs)} ms · ${pixels}`;
}

/** The recording of fingers under way or done last: it outlives the sheet, which is closed while they are recorded. */
let recording: FingerTrace | undefined;
let recorded: string | undefined;

/** Records what fingers do, and gives it as a text to send on: for whoever looks into what goes wrong. */
function Fingers({ stage, close }: { readonly stage: SheetProps["stage"]; readonly close: () => void }) {
	const { t } = useMessages(messages);
	const [text, setText] = useState(recorded);
	const press = () => {
		if (recording !== undefined) {
			recording.stop();
			setText(recorded);
			return;
		}
		const element = stage();
		if (element === null) return;
		const started: FingerTrace = new FingerTrace(element, () => {
			recorded = started.text();
			recording = undefined;
		});
		recording = started;
		close();
	};
	return (
		<>
			<ActionRow
				data={{ "data-screen-record": "" }}
				label={recording === undefined ? t("recordFingers") : t("stopRecording", recording.count)}
				onChoose={press}
				plain
			/>
			{text === undefined ? null : (
				<ValueRow
					control={<Button onClick={() => void navigator.clipboard.writeText(text)}>{t("copyRecording")}</Button>}
					data={{ "data-screen-recorded": text }}
					label={`${Math.ceil(text.length / 1000)} kB`}
				/>
			)}
		</>
	);
}

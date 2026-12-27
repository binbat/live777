<script lang="ts">
import type { Stream } from "../api";

export interface StreamTableProps {
    getStreams?: () => Promise<Stream[]>;
    streamsSSEUrl?: string;
    onUnauthorized?: () => void;
    getWhepUrl?: (streamId: string) => string;
    getWhipUrl?: (streamId: string) => string;
    /**
     * Cluster mode (liveman): resolve the aliases of the nodes hosting a
     * stream. When set, the Source menu action shows on every row and the
     * source dialog probes these nodes for the stream's encoder source,
     * instead of gating rows by the single-node `/api/sources` poll.
     */
    getStreamNodes?: (streamId: string) => Promise<string[]>;
    showCascade?: boolean;
    features?: {
        player?: boolean;
        debugger?: boolean;
        recording?: boolean;
        autoDetectRecording?: boolean;
        recordingPlayback?: boolean;
        source?: boolean;
    };
}
</script>

<script setup lang="ts">
import {
    computed,
    onMounted,
    onUnmounted,
    ref,
    toValue,
    useTemplateRef,
    watch,
    watchEffect,
    type ComputedRef,
    type MaybeRefOrGetter,
} from "vue";
import { ArrowPathIcon, ArrowRightEndOnRectangleIcon, ChevronDownIcon, ChevronUpIcon, PlusIcon } from "@heroicons/vue/24/outline";

import {
    type CapabilityProbeStatus,
    type SessionConnectionState,
    type Stream as StreamType,
    deleteStream,
    getRecordingStatus,
    getSources,
    getStreams,
    parseStreamsSSE,
    probeRecorderFeature,
    startRecording,
    stopRecording,
} from "../api";
import { formatBitrate, formatBytes, formatTime, formatTimeShort, nextSeqId } from "../utils";
import { useRefreshTimer } from "../hooks/use-refresh-timer";
import { useStreamSSE } from "../hooks/use-stream-sse";
import { useToken } from "../context";

import ClientsDialog, { type IClientsDialog } from "./dialog-clients.vue";
import SourceDialog, { type ISourceDialog } from "./dialog-source.vue";
import CascadeDialog, { type ICascadeDialog } from "./dialog-cascade.vue";
import PreviewDialog, { type IPreviewDialog } from "./dialog-preview.vue";
import WebStreamDialog, { type IWebStreamDialog } from "./dialog-web-stream.vue";
import NewStreamDialog, { type INewStreamDialog } from "./dialog-new-stream.vue";

const ACTIVE_STATES: SessionConnectionState[] = ["new", "connecting", "connected"];

function countActiveSessions(sessions: { state: SessionConnectionState }[]): number {
    return sessions.filter(s => ACTIVE_STATES.includes(s.state)).length;
}

function cascadeSessionCount(s: StreamType): number {
    return countActiveSessions(s.publish.sessions.filter(t => t.cascade))
        + countActiveSessions(s.subscribe.sessions.filter(t => t.cascade));
}

type SortKey = "id" | "publisher" | "subscriber" | "in" | "out" | "cascade" | "createdAt";

const SORT_COLUMNS: { key: SortKey; label: string; title?: string }[] = [
    { key: "id", label: "ID" },
    { key: "publisher", label: "Pub", title: "Publisher" },
    { key: "subscriber", label: "Sub", title: "Subscriber" },
    { key: "in", label: "In" },
    { key: "out", label: "Out" },
    { key: "cascade", label: "Cas", title: "Cascade" },
    { key: "createdAt", label: "Created" },
];

// The table is fixed-layout in thirds: the id column and the operation
// column take a third each, the data columns share the middle third sized
// for their content (session counts are almost always below 100).
const COLUMN_PADDING: Record<SortKey, string> = {
    id: "px-2",
    publisher: "px-1",
    subscriber: "px-1",
    in: "px-2",
    out: "px-2",
    cascade: "px-1",
    createdAt: "px-1",
};

const SORT_FNS: Record<SortKey, (a: StreamType, b: StreamType) => number> = {
    id: (a, b) => a.id.localeCompare(b.id),
    publisher: (a, b) => countActiveSessions(a.publish.sessions) - countActiveSessions(b.publish.sessions),
    subscriber: (a, b) => countActiveSessions(a.subscribe.sessions) - countActiveSessions(b.subscribe.sessions),
    in: (a, b) => (a.stats?.publish.bitrate ?? 0) - (b.stats?.publish.bitrate ?? 0),
    out: (a, b) => (a.stats?.subscribe.bitrate ?? 0) - (b.stats?.subscribe.bitrate ?? 0),
    cascade: (a, b) => cascadeSessionCount(a) - cascadeSessionCount(b),
    createdAt: (a, b) => a.createdAt - b.createdAt,
};

type ConnectionStatus = "connected" | "connecting" | "reconnecting" | "disconnected" | "error";

interface StreamsDataSource {
    data: ComputedRef<StreamType[]>;
    isRefreshing: ComputedRef<boolean>;
    updateData: () => void | Promise<void>;
    toggleTimer: () => void;
    connectionStatus: ComputedRef<ConnectionStatus | undefined>;
}

function useStreamsDataSource(
    fetchStreams: () => Promise<StreamType[]>,
    streamsSSEUrl: MaybeRefOrGetter<string | undefined>,
    onUnauthorized?: () => void,
): StreamsDataSource {
    const sseEnabled = ref(true);
    const token = useToken();
    const sse = useStreamSSE<StreamType[]>(
        {
            url: () => toValue(streamsSSEUrl) ?? null,
            token,
            parse: parseStreamsSSE,
            enabled: sseEnabled,
            onUnauthorized,
        },
        [],
    );
    const polling = useRefreshTimer<StreamType[]>([], fetchStreams);
    const isSSE = computed(() => !!toValue(streamsSSEUrl));

    const connectionStatus = computed<ConnectionStatus | undefined>(() => {
        if (!isSSE.value) {
            return undefined;
        }
        if (!sseEnabled.value) {
            return "disconnected";
        }
        if (sse.error.value) {
            return "error";
        }
        if (sse.connected.value) {
            return "connected";
        }
        if (sse.reconnecting.value) {
            return "reconnecting";
        }
        return "connecting";
    });

    return {
        data: computed(() => (isSSE.value ? sse.data.value : polling.data.value)),
        isRefreshing: computed(() => (isSSE.value ? sseEnabled.value : polling.isRefreshing.value)),
        updateData: () => (isSSE.value ? sse.reconnect() : polling.updateData()),
        toggleTimer: () => {
            if (isSSE.value) {
                sseEnabled.value = !sseEnabled.value;
            } else {
                polling.toggleTimer();
            }
        },
        connectionStatus,
    };
}

const props = defineProps<StreamTableProps>();

const token = useToken();
const {
    data: streamsData,
    isRefreshing,
    updateData,
    toggleTimer,
    connectionStatus,
} = useStreamsDataSource(
    props.getStreams ?? (() => getStreams().catch(() => [])),
    () => props.streamsSSEUrl,
    props.onUnauthorized,
);

const selectedStreamId = ref("");
const cascadePullDialog = useTemplateRef<ICascadeDialog>("cascadePullDialog");
const cascadePushDialog = useTemplateRef<ICascadeDialog>("cascadePushDialog");
const clientsDialog = useTemplateRef<IClientsDialog>("clientsDialog");
const sourceDialog = useTemplateRef<ISourceDialog>("sourceDialog");
const newStreamDialog = useTemplateRef<INewStreamDialog>("newStreamDialog");
const webStreams = ref<string[]>([]);
const newStreamId = ref("");
const webStreamDialogs = new Map<string, IWebStreamDialog>();
const previewStreams = ref<string[]>([]);
const previewStreamId = ref("");
const previewDialogs = new Map<string, IPreviewDialog>();

// Sorting lives in the component so it covers both data paths (SSE pushes
// arrive in the server's map order, never sorted) and stays stable across
// refreshes; the id tie-break means equal keys never reshuffle rows.
// The selection persists across page loads.
const SORT_KEY_STORAGE = "shared:streams-table:sort-key";
const SORT_ASC_STORAGE = "shared:streams-table:sort-asc";

const storedSortKey = localStorage.getItem(SORT_KEY_STORAGE);
const sortKey = ref<SortKey>(
    SORT_COLUMNS.some(col => col.key === storedSortKey) ? (storedSortKey as SortKey) : "createdAt",
);
const sortAsc = ref(localStorage.getItem(SORT_ASC_STORAGE) !== "false");

watch([sortKey, sortAsc], ([key, asc]) => {
    localStorage.setItem(SORT_KEY_STORAGE, key);
    localStorage.setItem(SORT_ASC_STORAGE, String(asc));
});

const sortedStreams = computed(() => {
    const cmp = SORT_FNS[sortKey.value];
    const dir = sortAsc.value ? 1 : -1;
    return [...streamsData.value].sort((a, b) => {
        const primary = cmp(a, b);
        return primary !== 0 ? dir * primary : a.id.localeCompare(b.id);
    });
});

const toggleSort = (key: SortKey) => {
    if (sortKey.value === key) {
        sortAsc.value = !sortAsc.value;
    } else {
        sortKey.value = key;
        sortAsc.value = true;
    }
};

const setWebStreamDialog = (id: string, el: unknown) => {
    if (el) {
        webStreamDialogs.set(id, el as IWebStreamDialog);
    } else {
        webStreamDialogs.delete(id);
    }
};

const setPreviewDialog = (id: string, el: unknown) => {
    if (el) {
        previewDialogs.set(id, el as IPreviewDialog);
    } else {
        previewDialogs.delete(id);
    }
};

const features = computed(() => ({
    player: true,
    debugger: true,
    recording: true,
    autoDetectRecording: false,
    recordingPlayback: true,
    source: false,
    ...props.features,
}));

// refresh when the token changes; immediate matches the original Preact
// effect, which also ran once on mount (initial fetch for polling mode)
watch(token, () => {
    void updateData();
}, { immediate: true });

const recordingAvailable = ref(features.value.recording);
const recordingStates = ref<Record<string, boolean>>({});
const recordDialogOpen = ref(false);
const recordDialogStreamId = ref("");
const recordBusy = ref(false);
const recordError = ref("");
const recordMpd = ref("");
const confirmStopOpen = ref(false);
const confirmStopBusy = ref(false);

watchEffect((onCleanup) => {
    void token.value;
    if (!features.value.recording) {
        recordingAvailable.value = false;
        return;
    }

    if (!features.value.autoDetectRecording) {
        recordingAvailable.value = features.value.recording;
        return;
    }

    let disposed = false;
    onCleanup(() => {
        disposed = true;
    });
    (async () => {
        const status: CapabilityProbeStatus = await probeRecorderFeature();
        if (disposed) {
            return;
        }

        if (status === "available") {
            recordingAvailable.value = true;
        } else if (status === "unavailable") {
            recordingAvailable.value = false;
        } else {
            recordingAvailable.value = features.value.recording;
        }
    })();
});

watch([streamsData, recordingAvailable], () => {
    if (!recordingAvailable.value) {
        recordingStates.value = {};
        return;
    }

    // refresh recording status for visible streams
    (async () => {
        const states: Record<string, boolean> = {};
        for (const s of streamsData.value) {
            try {
                states[s.id] = await getRecordingStatus(s.id);
            } catch {
                states[s.id] = false;
            }
        }
        recordingStates.value = states;
    })();
}, { immediate: true });

// Streams with a configured source, polled from the single-node
// /api/sources (liveion). Cluster mode (liveman, getStreamNodes set)
// skips this poll: its source API is node-pinned, so the Source menu
// action shows on every row and the dialog discovers the owning node
// instead. Sources change only through the admin API, so a slow poll is
// enough.
const sourceStreams = ref<Set<string>>(new Set());
watchEffect((onCleanup) => {
    void token.value;
    if (!features.value.source || props.getStreamNodes) {
        sourceStreams.value = new Set();
        return;
    }
    let disposed = false;
    const refresh = async () => {
        try {
            const res = await getSources();
            if (!disposed) {
                sourceStreams.value = new Set(res.sources.map(s => s.stream_id));
            }
        } catch {
            if (!disposed) {
                sourceStreams.value = new Set();
            }
        }
    };
    void refresh();
    const timer = setInterval(() => void refresh(), 10_000);
    onCleanup(() => {
        disposed = true;
        clearInterval(timer);
    });
});

const selectedStreamSessions = computed(
    () => streamsData.value.find(s => s.id == selectedStreamId.value)?.subscribe.sessions ?? []
);

const handleViewClients = (id: string) => {
    selectedStreamId.value = id;
    clientsDialog.value?.show();
};

const sourceAvailable = (id: string) =>
    features.value.source && (props.getStreamNodes ? true : sourceStreams.value.has(id));

const handleViewSource = async (id: string) => {
    if (props.getStreamNodes) {
        const aliases = await props.getStreamNodes(id).catch(() => [] as string[]);
        sourceDialog.value?.show(id, aliases);
    } else {
        sourceDialog.value?.show(id);
    }
};

const handleCascadePullStream = () => {
    const id = nextSeqId("pull-", streamsData.value.map(s => s.id));
    cascadePullDialog.value?.show(id);
};

const handleCascadePushStream = (id: string) => {
    cascadePushDialog.value?.show(id);
};

const handlePreview = (id: string) => {
    if (previewStreams.value.includes(id)) {
        previewDialogs.get(id)?.show(id);
    } else {
        previewStreams.value = [...previewStreams.value, id];
        previewStreamId.value = id;
    }
};

// the dialog for a freshly added preview mounts in the same render pass that
// triggered this watch, so flush: "post" (Preact effects ran after render)
watch(previewStreamId, id => {
    previewDialogs.get(id)?.show(id);
}, { flush: "post" });

const handlePreviewStop = (id: string) => {
    previewStreamId.value = "";
    previewStreams.value = previewStreams.value.filter(s => s !== id);
};

const handleNewStream = () => {
    const id = nextSeqId("web-", webStreams.value.concat(streamsData.value.map(s => s.id)));
    newStreamDialog.value?.show(id);
};

const handleNewStreamId = (id: string) => {
    webStreams.value = [...webStreams.value, id];
    newStreamId.value = id;
};

watch(newStreamId, id => {
    webStreamDialogs.get(id)?.show(id);
}, { flush: "post" });

const handleOpenWebStream = (id: string) => {
    webStreamDialogs.get(id)?.show(id);
};

const handleWebStreamStop = (id: string) => {
    newStreamId.value = "";
    webStreams.value = webStreams.value.filter(s => s !== id);
};

const handleOpenPlayerPage = (id: string) => {
    const params = new URLSearchParams();
    params.set("id", id);
    params.set("autoplay", "");
    params.set("muted", "");
    params.set("reconnect", "3000");
    params.set("token", token.value);
    const url = new URL(`/tools/player.html?${params.toString()}`, location.origin);
    window.open(url);
};

const handleOpenDebuggerPage = (id: string) => {
    const params = new URLSearchParams();
    params.set("id", id);
    params.set("token", token.value);
    const url = new URL(`/tools/debugger.html?${params.toString()}`, location.origin);
    window.open(url);
};

// The "More" menu teleports to <body>: the table scrolls horizontally
// inside an overflow-x-auto wrapper on mobile, which would clip an
// in-cell dropdown (overflow-x: auto forces overflow-y clipping too).
// The stream is kept on the state so menu-only actions (the
// `extra-actions` slot) receive the row's stream object.
const moreMenu = ref<{ id: string; stream: StreamType; top: number; right: number; openedAt: number } | null>(null);
const toggleMoreMenu = (stream: StreamType, event: MouseEvent) => {
    if (moreMenu.value?.id === stream.id) {
        moreMenu.value = null;
        return;
    }
    const rect = (event.currentTarget as HTMLElement).getBoundingClientRect();
    moreMenu.value = {
        id: stream.id,
        stream,
        top: rect.bottom + 4,
        right: Math.max(8, window.innerWidth - rect.right),
        openedAt: Date.now(),
    };
};
const closeMoreMenu = () => {
    moreMenu.value = null;
};
// scroll events from a scroll-into-view (e.g. touch tap) can arrive
// right after the click that opened the menu; ignore those
const passiveCloseMoreMenu = () => {
    if (moreMenu.value && Date.now() - moreMenu.value.openedAt < 300) return;
    moreMenu.value = null;
};
onMounted(() => window.addEventListener("resize", passiveCloseMoreMenu));
onUnmounted(() => window.removeEventListener("resize", passiveCloseMoreMenu));

// Media statistics (issue #252): sum of all streams' rates and
// cumulative bytes. Liveman marks merged cluster snapshots as node-work
// totals because cascade hops are counted on each relay node.
const statsTotals = computed(() => streamsData.value.reduce(
    (acc, s) => ({
        rateIn: acc.rateIn + (s.stats?.publish.bitrate ?? 0),
        rateOut: acc.rateOut + (s.stats?.subscribe.bitrate ?? 0),
        bytesIn: acc.bytesIn + (s.stats?.publish.bytes ?? 0),
        bytesOut: acc.bytesOut + (s.stats?.subscribe.bytes ?? 0),
    }),
    { rateIn: 0, rateOut: 0, bytesIn: 0, bytesOut: 0 },
));
const statsLabel = computed(() => streamsData.value.some(s => s.statsScope === "clusterNodeWork") ? "Node work" : "Total");

const handleDestroyStream = async (id: string) => {
    await deleteStream(id);
    await updateData();
};

const openRecordDialog = (id: string) => {
    if (!recordingAvailable.value) {
        return;
    }
    if (recordingStates.value[id]) {
        recordDialogStreamId.value = id;
        confirmStopOpen.value = true;
        return;
    }
    recordDialogStreamId.value = id;
    recordError.value = "";
    recordMpd.value = "";
    recordDialogOpen.value = true;
};

const closeRecordDialog = () => {
    recordDialogOpen.value = false;
    recordBusy.value = false;
    recordError.value = "";
    recordMpd.value = "";
};

const handleConfirmRecord = async () => {
    if (!recordDialogStreamId.value) return;
    try {
        recordBusy.value = true;
        recordError.value = "";
        const res = await startRecording(recordDialogStreamId.value);
        recordingStates.value = { ...recordingStates.value, [recordDialogStreamId.value]: true };
        recordMpd.value = res.mpd_path;
    } catch (error: unknown) {
        const message = error instanceof Error ? error.message : "Failed to start recording";
        recordError.value = message;
    } finally {
        recordBusy.value = false;
    }
};

const handlePlayNow = () => {
    if (!features.value.recordingPlayback) return;
    if (!recordDialogStreamId.value || !recordMpd.value) return;
    const params = new URLSearchParams();
    params.set("mpd", recordMpd.value);
    if (token.value) params.set("token", token.value);
    const url = new URL(`/tools/dash.html?${params.toString()}`, location.origin);
    window.open(url.toString(), "_blank");
    closeRecordDialog();
};

const handleConfirmStop = async () => {
    confirmStopBusy.value = true;
    try {
        await stopRecording(recordDialogStreamId.value);
        recordingStates.value = { ...recordingStates.value, [recordDialogStreamId.value]: false };
    } finally {
        confirmStopBusy.value = false;
        confirmStopOpen.value = false;
        recordDialogStreamId.value = "";
    }
};

const handleCancelStop = () => {
    confirmStopOpen.value = false;
    recordDialogStreamId.value = "";
};
</script>

<template>
    <div class="flex flex-wrap items-center gap-x-2 gap-y-1 px-4 py-2">
        <span class="font-bold text-lg">Streams</span>
        <div aria-label="Badge" class="badge badge-ghost font-bold mr-auto">{{ streamsData.length }}</div>
        <span
            class="text-sm opacity-70"
            :title="`${statsLabel} in ${formatBytes(statsTotals.bytesIn)} / out ${formatBytes(statsTotals.bytesOut)}`"
        >
            {{ statsLabel }}: {{ formatBitrate(statsTotals.rateIn) }} in · {{ formatBitrate(statsTotals.rateOut) }} out
        </span>
        <button v-if="showCascade" class="btn btn-sm btn-ghost gap-2" @click="handleCascadePullStream">
            <ArrowRightEndOnRectangleIcon class="size-4 stroke-current" />
            Cascade Pull
        </button>
        <span
            v-if="connectionStatus"
            :title="`SSE ${connectionStatus}`"
            class="inline-block size-2 rounded-full"
            :class="{
                'bg-success': connectionStatus === 'connected',
                'bg-warning animate-pulse': connectionStatus === 'connecting',
                'bg-base-300 animate-pulse': connectionStatus === 'reconnecting',
                'bg-error': connectionStatus === 'error',
                'bg-base-300': connectionStatus === 'disconnected',
            }"
        />
        <button class="btn btn-sm btn-ghost gap-2" @click="toggleTimer">
            Auto Refresh
            <input type="checkbox" class="checkbox checkbox-xs" :checked="isRefreshing" />
        </button>
        <button class="btn btn-sm btn-ghost gap-2" @click="updateData">
            Refresh
            <ArrowPathIcon class="size-4 stroke-current" />
        </button>
    </div>

    <div class="overflow-x-auto" @scroll.passive="passiveCloseMoreMenu">
        <table class="table whitespace-nowrap w-full min-w-[1024px] table-fixed">
            <colgroup>
                <col class="w-[33%]" />
                <col class="w-[4%]" />
                <col class="w-[4%]" />
                <col class="w-[8%]" />
                <col class="w-[8%]" />
                <col class="w-[4%]" />
                <col class="w-[7%]" />
                <col class="w-[32%]" />
            </colgroup>
            <thead>
                <tr>
                    <th
                        v-for="col in SORT_COLUMNS"
                        :key="col.key"
                        class="whitespace-normal"
                        :class="COLUMN_PADDING[col.key]"
                        :aria-sort="sortKey === col.key ? (sortAsc ? 'ascending' : 'descending') : 'none'"
                    >
                        <button
                            class="inline-flex cursor-pointer select-none items-center gap-0.5"
                            :title="col.title"
                            @click="toggleSort(col.key)"
                        >
                            {{ col.label }}
                            <ChevronUpIcon v-if="sortKey === col.key && sortAsc" class="size-3.5" />
                            <ChevronDownIcon v-else-if="sortKey === col.key" class="size-3.5" />
                        </button>
                    </th>
                    <td class="px-2"><span>Operation</span></td>
                </tr>
            </thead>
            <tbody>
                <tr v-for="i in sortedStreams" :key="i.id">
                    <th class="px-2">
                        <!-- long ids are ellipsized to keep the row on one
                             line; the full id is on the tooltip -->
                        <div class="flex items-center">
                            <span class="min-w-0 truncate" :title="i.id">{{ i.id }}</span>
                            <div
                                v-if="i.onDemand && countActiveSessions(i.publish.sessions) > 0"
                                aria-label="Badge"
                                class="badge badge-sm badge-info ml-2 flex-none"
                            >on-demand</div>
                            <div
                                v-else-if="i.onDemand"
                                aria-label="Badge"
                                class="badge badge-sm badge-ghost ml-2 flex-none"
                            >standby</div>
                            <div
                                v-if="!i.onDemand && i.provisioned"
                                aria-label="Badge"
                                class="badge badge-sm badge-ghost ml-2 flex-none"
                            >config</div>
                            <div
                                v-if="recordingStates[i.id]"
                                aria-label="Badge"
                                class="badge badge-sm badge-success ml-2 flex-none"
                            >rec</div>
                        </div>
                    </th>
                    <td class="px-1"><span class="tabular-nums">{{ countActiveSessions(i.publish.sessions) }}</span></td>
                    <td class="px-1"><span class="tabular-nums">{{ countActiveSessions(i.subscribe.sessions) }}</span></td>
                    <td class="px-2">
                        <span
                            class="block text-right tabular-nums"
                            :title="`${formatBytes(i.stats?.publish.bytes ?? 0)} ${i.statsScope === 'clusterNodeWork' ? 'node work' : 'total'}`"
                        >
                            {{ formatBitrate(i.stats?.publish.bitrate ?? 0) }}
                        </span>
                    </td>
                    <td class="px-2">
                        <span
                            class="block text-right tabular-nums"
                            :title="`${formatBytes(i.stats?.subscribe.bytes ?? 0)} ${i.statsScope === 'clusterNodeWork' ? 'node work' : 'total'}`"
                        >
                            {{ formatBitrate(i.stats?.subscribe.bitrate ?? 0) }}
                        </span>
                    </td>
                    <td class="px-1"><span class="tabular-nums">{{ cascadeSessionCount(i) }}</span></td>
                    <td class="px-1">
                        <span class="tabular-nums" :title="formatTime(i.createdAt)">{{ formatTimeShort(i.createdAt) }}</span>
                    </td>
                    <td class="px-2">
                        <div class="flex flex-nowrap gap-1">
                            <button
                                class="btn btn-sm"
                                :class="{ 'btn-info': previewStreams.includes(i.id) }"
                                @click="handlePreview(i.id)"
                            >Preview</button>
                            <button class="btn btn-sm" @click="handleViewClients(i.id)">Clients</button>
                            <button
                                v-if="showCascade || features.player || features.debugger || sourceAvailable(i.id) || recordingAvailable || $slots['extra-actions']"
                                class="btn btn-sm"
                                @click="toggleMoreMenu(i, $event)"
                            >More</button>
                            <!-- disabled buttons don't fire mouse events in
                                 some browsers, so the tooltip lives on the
                                 wrapper -->
                            <span :title="i.provisioned ? 'Configured streams cannot be deleted' : undefined">
                                <button
                                    class="btn btn-sm btn-error"
                                    :class="{ 'btn-disabled': i.provisioned }"
                                    :disabled="i.provisioned"
                                    @click="handleDestroyStream(i.id)"
                                >Destroy</button>
                            </span>
                        </div>
                    </td>
                </tr>
                <tr v-if="streamsData.length === 0">
                    <td colspan="8" class="text-center">N/A</td>
                </tr>
            </tbody>
        </table>
    </div>

    <div v-if="recordingAvailable && recordDialogOpen" class="modal modal-open">
        <div class="modal-box">
            <h3 class="font-bold text-lg">Start Recording</h3>
            <p class="py-2 text-sm opacity-80">Stream: <span class="font-mono">{{ recordDialogStreamId }}</span></p>
            <div v-if="recordError" class="alert alert-error my-2">
                <span>{{ recordError }}</span>
            </div>
            <div v-if="recordMpd" class="alert alert-success my-2">
                <span>Recording started. MPD: <span class="font-mono break-all">{{ recordMpd }}</span></span>
            </div>
            <div class="modal-action">
                <template v-if="!recordMpd">
                    <button
                        class="btn btn-primary"
                        :class="{ 'btn-disabled': recordBusy }"
                        :disabled="recordBusy"
                        @click="handleConfirmRecord"
                    >{{ recordBusy ? "Starting…" : "Start" }}</button>
                    <button class="btn btn-ghost" @click="closeRecordDialog">Cancel</button>
                </template>
                <template v-else>
                    <button v-if="features.recordingPlayback" class="btn btn-success" @click="handlePlayNow">Play now</button>
                    <button class="btn btn-ghost" @click="closeRecordDialog">Close</button>
                </template>
            </div>
        </div>
    </div>

    <div v-if="recordingAvailable && confirmStopOpen" class="modal modal-open">
        <div class="modal-box">
            <h3 class="font-bold text-lg">Stop Recording</h3>
            <p class="py-2 text-sm opacity-80">
                Are you sure you want to stop recording for stream
                <span class="font-mono">{{ recordDialogStreamId }}</span>?
            </p>
            <div class="modal-action">
                <button
                    class="btn btn-error"
                    :class="{ 'btn-disabled': confirmStopBusy }"
                    :disabled="confirmStopBusy"
                    @click="handleConfirmStop"
                >{{ confirmStopBusy ? "Stopping…" : "Confirm" }}</button>
                <button class="btn btn-ghost" @click="handleCancelStop">Cancel</button>
            </div>
        </div>
    </div>

    <div class="flex gap-2 p-4">
        <button class="btn btn-sm btn-primary gap-2" @click="handleNewStream">
            <PlusIcon class="size-5 stroke-current" />
            New Stream
        </button>
        <button v-for="s in webStreams" :key="s" class="btn btn-sm" @click="handleOpenWebStream(s)">{{ s }}</button>
    </div>

    <ClientsDialog
        ref="clientsDialog"
        :id="selectedStreamId"
        :sessions="selectedStreamSessions"
        @client-kicked="updateData"
    />

    <SourceDialog ref="sourceDialog" />

    <template v-if="showCascade">
        <CascadeDialog ref="cascadePullDialog" mode="pull" />
        <CascadeDialog ref="cascadePushDialog" mode="push" />
    </template>

    <PreviewDialog
        v-for="s in previewStreams"
        :key="s"
        :ref="(el) => setPreviewDialog(s, el)"
        :get-whep-url="getWhepUrl"
        @stop="handlePreviewStop(s)"
    />

    <NewStreamDialog
        ref="newStreamDialog"
        @new-stream-id="handleNewStreamId"
        @stream-created="updateData"
    />

    <WebStreamDialog
        v-for="s in webStreams"
        :key="s"
        :ref="(el) => setWebStreamDialog(s, el)"
        :get-whip-url="getWhipUrl"
        @stop="handleWebStreamStop(s)"
    />

    <Teleport to="body">
        <template v-if="moreMenu">
            <div class="fixed inset-0 z-40" @click="closeMoreMenu" />
            <ul
                class="menu fixed z-50 bg-base-100 rounded-box w-40 p-2 shadow"
                :style="{ top: `${moreMenu.top}px`, right: `${moreMenu.right}px` }"
            >
                <li v-if="sourceAvailable(moreMenu.id)">
                    <a @click="handleViewSource(moreMenu.id); closeMoreMenu()">Source</a>
                </li>
                <li v-if="recordingAvailable">
                    <a @click="openRecordDialog(moreMenu.id); closeMoreMenu()">{{ recordingStates[moreMenu.id] ? "Stop Recording" : "Record" }}</a>
                </li>
                <li v-if="showCascade">
                    <a @click="handleCascadePushStream(moreMenu.id); closeMoreMenu()">Cascade Push</a>
                </li>
                <li v-if="features.player">
                    <a @click="handleOpenPlayerPage(moreMenu.id); closeMoreMenu()">Player</a>
                </li>
                <li v-if="features.debugger">
                    <a @click="handleOpenDebuggerPage(moreMenu.id); closeMoreMenu()">Debugger</a>
                </li>
                <!-- app-specific row actions (e.g. liveman's Create token);
                     the click bubbles here so the menu always closes -->
                <li v-if="$slots['extra-actions']" @click="closeMoreMenu">
                    <slot name="extra-actions" :stream="moreMenu.stream" />
                </li>
            </ul>
        </template>
    </Teleport>
</template>

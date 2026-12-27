<script setup lang="ts">
import { computed, ref, useTemplateRef, watch } from "vue";
import { ArrowPathIcon, ChevronDownIcon, ChevronUpIcon, InformationCircleIcon } from "@heroicons/vue/24/outline";

import { useToken } from "@/shared/context";
import { useStreamSSE } from "@/shared/hooks/use-stream-sse";

import { type Node, NODES_SSE_URL, getNodes, parseNodesSSE } from "../api";
import NodeInfoDialog, { type INodeInfoDialog } from "./dialog-node-info.vue";

const props = defineProps<{ onUnauthorized?: () => void }>();
const token = useToken();
const sseEnabled = ref(true);
const sse = useStreamSSE<Node[]>(
    {
        url: NODES_SSE_URL,
        token,
        parse: parseNodesSSE,
        enabled: sseEnabled,
        onUnauthorized: props.onUnauthorized,
    },
    [],
);
const nodes = sse.data;
const isRefreshing = sseEnabled;
const connectionStatus = computed(() => {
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
const toggleTimer = () => {
    sseEnabled.value = !sseEnabled.value;
};
const updateData = () => {
    if (sseEnabled.value) {
        sse.reconnect();
    } else {
        void getNodes()
            .then(list => {
                sse.data.value = list;
            })
            .catch(() => {});
    }
};

function nodeUrl(alias: string): string {
    const urlObject = new URL(location.href);
    urlObject.searchParams.set("nodes", alias);
    return urlObject.toString();
}

function delayMs(n: Node): number {
    const m = /^(\d+)ms$/.exec(n.duration);
    return m ? parseInt(m[1]) : Number.POSITIVE_INFINITY;
}

type SortKey = "alias" | "status" | "delay" | "version";

const SORT_COLUMNS: { key: SortKey; label: string }[] = [
    { key: "alias", label: "Alias" },
    { key: "status", label: "Status" },
    { key: "delay", label: "Delay" },
    { key: "version", label: "Version" },
];

const SORT_FNS: Record<SortKey, (a: Node, b: Node) => number> = {
    alias: (a, b) => a.alias.localeCompare(b.alias),
    status: (a, b) => a.status.localeCompare(b.status),
    delay: (a, b) => delayMs(a) - delayMs(b),
    version: (a, b) => (a.info?.version ?? "").localeCompare(b.info?.version ?? ""),
};

// Component-side sorting keeps row order stable across auto-refresh
// (the server's map order is not meaningful); alias is the tie-break.
// The selection persists across page loads.
const SORT_KEY_STORAGE = "liveman:nodes-table:sort-key";
const SORT_ASC_STORAGE = "liveman:nodes-table:sort-asc";

const storedSortKey = localStorage.getItem(SORT_KEY_STORAGE);
const sortKey = ref<SortKey>(
    SORT_COLUMNS.some(col => col.key === storedSortKey) ? (storedSortKey as SortKey) : "alias",
);
const sortAsc = ref(localStorage.getItem(SORT_ASC_STORAGE) !== "false");

watch([sortKey, sortAsc], ([key, asc]) => {
    localStorage.setItem(SORT_KEY_STORAGE, key);
    localStorage.setItem(SORT_ASC_STORAGE, String(asc));
});

const sortedNodes = computed(() => {
    const cmp = SORT_FNS[sortKey.value];
    const dir = sortAsc.value ? 1 : -1;
    return [...nodes.value].sort((a, b) => {
        const primary = cmp(a, b);
        return primary !== 0 ? dir * primary : a.alias.localeCompare(b.alias);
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

const nodeInfoDialog = useTemplateRef<INodeInfoDialog>("nodeInfoDialog");
</script>

<template>
    <div class="flex flex-wrap items-center gap-x-2 gap-y-1 px-4 py-2">
        <span class="font-bold text-lg">Nodes</span>
        <div aria-label="Badge" class="badge badge-ghost font-bold mr-auto">{{ nodes.length }}</div>
        <span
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

    <div class="overflow-x-auto">
        <table class="table">
            <thead>
                <tr>
                    <th
                        v-for="col in SORT_COLUMNS"
                        :key="col.key"
                        :aria-sort="sortKey === col.key ? (sortAsc ? 'ascending' : 'descending') : 'none'"
                    >
                        <button
                            class="inline-flex cursor-pointer select-none items-center gap-0.5"
                            @click="toggleSort(col.key)"
                        >
                            {{ col.label }}
                            <ChevronUpIcon v-if="sortKey === col.key && sortAsc" class="size-3.5" />
                            <ChevronDownIcon v-else-if="sortKey === col.key" class="size-3.5" />
                        </button>
                    </th>
                    <td><span>API URL</span></td>
                    <td />
                </tr>
            </thead>
            <tbody>
                <tr v-for="n in sortedNodes" :key="n.alias">
                    <th><span>{{ n.alias }}</span></th>
                    <td><span>{{ n.status }}</span></td>
                    <td><span class="tabular-nums">{{ n.duration }}</span></td>
                    <td><span class="font-mono">{{ n.info?.version ?? "-" }}</span></td>
                    <td>
                        <a class="link link-hover break-all" :href="nodeUrl(n.alias)" target="_blank">{{ nodeUrl(n.alias) }}</a>
                    </td>
                    <td>
                        <button class="btn btn-sm btn-ghost btn-square" title="Node details" @click="nodeInfoDialog?.show(n)">
                            <InformationCircleIcon class="size-4 stroke-current" />
                        </button>
                    </td>
                </tr>
                <tr v-if="sortedNodes.length === 0">
                    <td colspan="6" class="text-center">N/A</td>
                </tr>
            </tbody>
        </table>
    </div>

    <NodeInfoDialog ref="nodeInfoDialog" />
</template>

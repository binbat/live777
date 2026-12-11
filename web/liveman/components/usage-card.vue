<script setup lang="ts">
import { computed, watch } from "vue";
import { ArrowPathIcon } from "@heroicons/vue/24/outline";

import { useToken } from "@/shared/context";
import { useRefreshTimer } from "@/shared/hooks/use-refresh-timer";
import { formatBytes } from "@/shared/utils";

import { type UsageTotals, getUsageTotals } from "../api";

const INGRESS_BYTES = "sfu.transport.ingress.bytes";
const EGRESS_BYTES = "sfu.transport.egress.bytes";

// null = the endpoint is unavailable (liveman built without the `usage`
// feature); an empty list = metering is on but nothing collected yet.
const { data: report, isRefreshing, updateData, toggleTimer } = useRefreshTimer<UsageTotals | null>(
    null,
    () => getUsageTotals().catch(() => null),
    5000,
);
const token = useToken();

// refresh when the token changes; immediate matches the nodes table, which
// also fetches once on mount
watch(token, () => {
    void updateData();
}, { immediate: true });

interface NodeUsage {
    nodeId: string;
    ingress: number;
    egress: number;
}

// The rollup rows are keyed by the node's configured node_id (the edge's
// own identity), which is not necessarily the liveman alias.
const perNode = computed<NodeUsage[]>(() => {
    const byNode = new Map<string, NodeUsage>();
    for (const row of report.value?.totals ?? []) {
        const entry = byNode.get(row.nodeId) ?? { nodeId: row.nodeId, ingress: 0, egress: 0 };
        if (row.measureKey === INGRESS_BYTES) entry.ingress += row.total;
        if (row.measureKey === EGRESS_BYTES) entry.egress += row.total;
        byNode.set(row.nodeId, entry);
    }
    return [...byNode.values()].sort((a, b) => (b.ingress + b.egress) - (a.ingress + a.egress));
});

const cluster = computed(() => perNode.value.reduce(
    (acc, n) => ({ ingress: acc.ingress + n.ingress, egress: acc.egress + n.egress }),
    { ingress: 0, egress: 0 },
));
</script>

<template>
    <div class="flex flex-wrap items-center gap-x-2 gap-y-1 px-4 py-2">
        <span class="font-bold text-lg">Usage</span>
        <div aria-label="Badge" class="badge badge-ghost font-bold mr-auto">all-time</div>
        <button class="btn btn-sm btn-ghost gap-2" @click="toggleTimer">
            Auto Refresh
            <input type="checkbox" class="checkbox checkbox-xs" :checked="isRefreshing" />
        </button>
        <button class="btn btn-sm btn-ghost gap-2" @click="updateData">
            Refresh
            <ArrowPathIcon class="size-4 stroke-current" />
        </button>
    </div>

    <div
        class="px-4 pb-2 text-sm opacity-70"
        title="Transport datagrams handled by the WebRTC stack, excluding IP/UDP/TCP headers; accumulated from per-session records, undercounts sessions whose counters reset"
    >
        Cluster traffic — in {{ formatBytes(cluster.ingress) }} / out {{ formatBytes(cluster.egress) }}
    </div>

    <div class="overflow-x-auto">
        <table class="table">
            <thead>
                <tr>
                    <th>Node</th>
                    <th>Ingress</th>
                    <th>Egress</th>
                </tr>
            </thead>
            <tbody>
                <tr v-for="n in perNode" :key="n.nodeId">
                    <th><span>{{ n.nodeId }}</span></th>
                    <td><span class="tabular-nums">{{ formatBytes(n.ingress) }}</span></td>
                    <td><span class="tabular-nums">{{ formatBytes(n.egress) }}</span></td>
                </tr>
                <tr v-if="report === null">
                    <td colspan="3" class="text-center">Usage metering unavailable</td>
                </tr>
                <tr v-else-if="perNode.length === 0">
                    <td colspan="3" class="text-center">N/A</td>
                </tr>
            </tbody>
        </table>
    </div>
</template>

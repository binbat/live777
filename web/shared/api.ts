import wretch from 'wretch';

import { makeAuthorizationMiddleware } from '../shared/authorization-middleware';

const authMiddleware = makeAuthorizationMiddleware();

const w = wretch().middlewares([authMiddleware]);

export const setAuthToken = authMiddleware.setAuthorization;
export const addUnauthorizedCallback = authMiddleware.addUnauthorizedCallback;
export const removeUnauthorizedCallback = authMiddleware.removeUnauthorizedCallback;

export function deleteSession(streamId: string, clientId: string) {
    return w.url(`/session/${streamId}/${clientId}`).delete().res();
}

export async function createStream(streamId: string, nodes: string | null = null): Promise<unknown> {
    let url = `/api/streams/${streamId}`;
    if (nodes !== null) {
        url += `?nodes=${nodes}`;
    }
    return w.url(url).post().res();
}

export function deleteStream(streamId: string) {
    return w.url(`/api/streams/${streamId}`).delete().res();
}

export type SessionConnectionState = 'new' | 'connecting' | 'connected' | 'disconnected' | 'failed' | 'closed';

/** Media statistics counters: cumulative bytes/packets and the current
 * sampled rate in bits per second. */
export interface Stats {
    bytes: number;
    packets: number;
    bitrate: number;
}

/** Per-stream statistics: inbound publisher / aggregate outbound subscribers. */
export interface StreamStats {
    publish: Stats;
    subscribe: Stats;
}

export type StatsScope = 'node' | 'clusterNodeWork';

export interface Stream {
    id: string;
    createdAt: number;
    publish: {
        leaveAt: number;
        sessions: Session[];
    };
    subscribe: {
        leaveAt: number;
        sessions: Session[];
    };
    /** Declared in the server config file; always listed, never auto-deleted. */
    provisioned?: boolean;
    /** Sources start on the first subscriber and stop after the last leaves. */
    onDemand?: boolean;
    /** Stream-level media statistics: inbound publisher / outbound subscribers. */
    stats?: StreamStats;
    /** Scope of stream-level media statistics. */
    statsScope?: StatsScope;
}

export interface Session {
    id: string;
    createdAt: number;
    leaveAt: number;
    state: SessionConnectionState;
    cascade?: {
        sourceUrl?: string;
        targetUrl?: string;
        sessionUrl: string;
    };
    reforward?: boolean;
    /** Media statistics for this session (inbound for publisher, outbound for subscriber). */
    stats?: Stats;
}

export interface Cascade {
    token?: string;
    sourceUrl?: string;
    targetUrl?: string;
}

export function getStreams() {
    return w.url('/api/streams/').get().json<Stream[]>();
}

export const STREAMS_SSE_URL = '/api/sse/streams';

export function parseStreamsSSE(data: string): Stream[] {
    const streams = JSON.parse(data) as Stream[];
    return streams.sort((a, b) => a.createdAt - b.createdAt);
}

export function cascade(streamId: string, params: Cascade) {
    return w.url(`/api/cascade/${streamId}`).post(params).res();
}

const recordUrl = (streamId: string) => `/api/record/${encodeURIComponent(streamId)}`;

export interface StartRecordingOptions {
    base_dir?: string | null;
    audio?: boolean;
    video?: boolean;
}

export interface StartRecordingResponse {
    id?: string;
    started?: boolean;
    record_id?: string;
    record_dir?: string;
    mpd_path: string;
    audio?: boolean;
    video?: boolean;
}

export interface RecordingStatusResponse {
    recording: boolean;
    audio?: boolean;
    video?: boolean;
}

export function startRecording(streamId: string, options: StartRecordingOptions = {}) {
    const payload: StartRecordingOptions = {
        ...options,
    };

    return w.url(recordUrl(streamId)).post(payload).json<StartRecordingResponse>();
}

export async function getRecordingStatus(streamId: string): Promise<boolean> {
    const { recording } = await w.url(recordUrl(streamId)).get().json<RecordingStatusResponse>();
    return recording;
}

export async function stopRecording(streamId: string): Promise<boolean> {
    const response = await w.url(recordUrl(streamId)).delete().res();
    if (!response.ok) {
        throw new Error(`Failed to stop recording (HTTP ${response.status})`);
    }

    const body = await response.text();
    if (!body.trim()) {
        return true;
    }

    try {
        const parsed = JSON.parse(body) as { stopped?: boolean };
        if (typeof parsed.stopped === 'boolean') {
            return parsed.stopped;
        }
    } catch {
        // fall through to default true
    }

    return true;
}

export interface SourceListEntry {
    id: string;
    stream_id: string;
    source_type: string;
    state: string;
}

export function getSources() {
    return w.url('/api/sources').get().json<{ sources: SourceListEntry[] }>();
}

// On liveman the same source routes are proxied one level deeper, pinned
// to a node: /api/sources/{alias}/{stream}/...
const sourceBaseUrl = (streamId: string, nodeAlias?: string) =>
    nodeAlias
        ? `/api/sources/${encodeURIComponent(nodeAlias)}/${encodeURIComponent(streamId)}`
        : `/api/sources/${encodeURIComponent(streamId)}`;
const sourceBitrateUrl = (streamId: string, nodeAlias?: string) => `${sourceBaseUrl(streamId, nodeAlias)}/bitrate`;
const sourceTierUrl = (streamId: string, nodeAlias?: string) => `${sourceBaseUrl(streamId, nodeAlias)}/tier`;

export type SourceBitrateMode = 'adaptive' | 'fixed';

export interface SourceBitrateStatus {
    stream_id: string;
    mode: SourceBitrateMode;
    bitrate: number | null;
    adaptive: boolean;
}

export function getSourceBitrate(streamId: string, nodeAlias?: string) {
    return w.url(sourceBitrateUrl(streamId, nodeAlias)).get().json<SourceBitrateStatus>();
}

export interface SourceTier {
    name: string;
    bitrate: number;
    width?: number;
    height?: number;
    fps?: number;
}

export interface SourceTierStatus {
    stream_id: string;
    active_tier: string | null;
    tiers: SourceTier[];
}

export interface ApplySourceTierResult {
    stream_id: string;
    tier: string;
    bitrate: number;
    rebuilt: boolean;
}

export function getSourceTier(streamId: string, nodeAlias?: string) {
    return w.url(sourceTierUrl(streamId, nodeAlias)).get().json<SourceTierStatus>();
}

export function applySourceTier(streamId: string, tier: string, nodeAlias?: string) {
    return w.url(sourceTierUrl(streamId, nodeAlias)).post({ tier }).json<ApplySourceTierResult>();
}

export interface ServerInfo {
    version: string;
    gitHash: string;
    buildTime: string;
    features: string[];
}

export function getServerInfo() {
    return w.url('/api/info').get().json<ServerInfo>();
}

export type CapabilityProbeStatus = 'available' | 'unavailable' | 'unauthorized';

let recorderProbeCache: CapabilityProbeStatus | null = null;

export async function probeRecorderFeature(force = false): Promise<CapabilityProbeStatus> {
    if (!force && recorderProbeCache && recorderProbeCache !== 'unauthorized') {
        return recorderProbeCache;
    }

    try {
        const info = await getServerInfo();
        const status: CapabilityProbeStatus = info.features.includes('recorder') ? 'available' : 'unavailable';
        recorderProbeCache = status;
        return status;
    } catch {
        recorderProbeCache = 'unavailable';
        return 'unavailable';
    }
}

let cascadeProbeCache: CapabilityProbeStatus | null = null;

export async function probeCascadeFeature(force = false): Promise<CapabilityProbeStatus> {
    if (!force && cascadeProbeCache && cascadeProbeCache !== 'unauthorized') {
        return cascadeProbeCache;
    }

    try {
        const info = await getServerInfo();
        const status: CapabilityProbeStatus = info.features.includes('cascade') ? 'available' : 'unavailable';
        cascadeProbeCache = status;
        return status;
    } catch {
        cascadeProbeCache = 'unavailable';
        return 'unavailable';
    }
}

export function getSegmentUrl(path: string) {
    return `/api/record/object/${encodeURI(path)}`;
}

export interface RecordingIndexEntry {
    record: string;
    mpd_path: string;
    duration_ms?: number | null;
}

export function getRecordingIndexStreams() {
    return w.url('/api/playback').get().json<string[]>();
}

export function getRecordingIndexByStream(stream: string) {
    return w.url(`/api/playback/${encodeURIComponent(stream)}`).get().json<RecordingIndexEntry[]>();
}

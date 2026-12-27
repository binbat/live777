import wretch from 'wretch';
import QueryStringAddon from 'wretch/addons/queryString';
import { WretchError } from 'wretch/resolver';

import { type ServerInfo, type Stream } from '../shared/api';
import { makeAuthorizationMiddleware } from '../shared/authorization-middleware';

const authMiddleware = makeAuthorizationMiddleware();

const w = wretch().addon(QueryStringAddon).middlewares([authMiddleware]);

export const setAuthToken = authMiddleware.setAuthorization;
export const addUnauthorizedCallback = authMiddleware.addUnauthorizedCallback;
export const removeUnauthorizedCallback = authMiddleware.removeUnauthorizedCallback;

export interface LoginResponse {
    token_type: string;
    access_token: string;
}

export function login(username: string, password: string) {
    return w.url('/api/login').post({ username, password }).json<LoginResponse>();
}

export interface Node {
    alias: string;
    url: string;
    duration: string;
    status: 'running' | 'stopped';
    /**
     * The node's own build info (GET /api/info), cached by liveman;
     * absent until the first successful fetch
     */
    info?: ServerInfo;
}

export function getNodes() {
    return w.url('/api/nodes/').get().json<Node[]>();
}

export const NODES_SSE_URL = '/api/sse/nodes';

export function parseNodesSSE(data: string): Node[] {
    return JSON.parse(data) as Node[];
}

export { type ServerInfo, type Stream };

export function getStreams(nodes?: string[]) {
    return w.url('/api/streams/').query({ nodes }).get().json<Stream[]>();
}

export interface StreamDetail {
    [key: string]: Stream;
}

export function getStreamDetail(streamId: string) {
    return w.url(`/api/streams/${streamId}`).get().json<StreamDetail>();
}

export interface UsageTotal {
    nodeId: string;
    streamId: string;
    measureKey: string;
    total: number;
}

export interface UsageTotals {
    totals: UsageTotal[];
}

export function getUsageTotals() {
    return w.url('/api/usage/totals').get().json<UsageTotals>();
}

export async function probeUsageFeature(): Promise<boolean> {
    try {
        await getUsageTotals();
        return true;
    } catch (error) {
        return error instanceof WretchError && error.status !== 401 && error.status !== 404;
    }
}

export interface CreateStreamTokenRequest {
    /**
     * stream id, use `*` match any stream id
     */
    id: string;
    /**
     * Validity duration (second)
     */
    duration: number;
    /**
     * can use whep
     */
    subscribe: boolean;
    /**
     * can use whip
     */
    publish: boolean;
    /**
     * can use cascade and delete stream
     */
    admin: boolean;
}

export interface StreamTokenResponse {
    token_type: string;
    access_token: string;
}

export function createStreamToken(req: CreateStreamTokenRequest) {
    return w.url('/api/token').post(req).json<StreamTokenResponse>();
}

export interface RecordingSession {
    id?: string;
    stream: string;
    start_ts: number;
    end_ts: number | null;
    duration_ms: number | null;
    mpd_path: string;
    status: 'Active' | 'Completed' | 'Failed' | 'Acked';
}

export interface RecordingSessionsResponse {
    sessions: RecordingSession[];
    total_count: number;
}

export interface RecordingSessionQuery {
    stream?: string;
    status?: string;
    start_ts?: number;
    end_ts?: number;
    limit?: number;
    offset?: number;
}

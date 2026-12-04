import { invoke } from '@tauri-apps/api/core';
import { withAuth, requestAuth, checkAuthSession } from './auth_api';
import { throwIfSearchAborted } from './latest_task_queue';

// Re-export auth functions for convenience
export { requestAuth, checkAuthSession };
export { initAuthListeners, lockSession } from './auth_api';

export const getThumbnailWarmupStatus = () => withAuth(
    () => invoke('storage_get_thumbnail_warmup_status'),
);
export const warmupThumbnails = (options = {}) => withAuth(
    () => invoke('storage_warmup_thumbnails'), options,
);
export const cancelThumbnailWarmup = () => withAuth(
    () => invoke('storage_cancel_thumbnail_warmup'), { autoPrompt: true },
);

export const REQUEST_DEADLINES = Object.freeze({
    imageMs: 15_000,
    thumbnailMs: 15_000,
    timelineImageMs: 15_000,
    detailMs: 15_000,
});

const createDeadlineError = (deadlineMs) => {
    const err = new Error(`deadline exceeded after ${deadlineMs}ms`);
    err.code = 'deadline_exceeded';
    return err;
};

// Simple request queue to limit concurrent pipe connections
export class RequestQueue {
    constructor(maxConcurrent = 3, maxPending = 200) {
        this.maxConcurrent = maxConcurrent;
        this.maxPending = maxPending;
        this.running = 0;
        this.queue = [];
        this.pendingByKey = new Map();
        this.runningByKey = new Map();
    }

    async enqueue(fn, options = {}) {
        const { priority = 'normal', key = null, dedupe = true, deadlineMs = null } = options;

        if (dedupe && key !== null && key !== undefined) {
            const existing = this.pendingByKey.get(key) || this.runningByKey.get(key);
            if (existing) {
                if (priority === 'high' && existing.priority !== 'high') {
                    existing.priority = 'high';
                    if (this.queue.includes(existing)) {
                        this.queue = this.queue.filter((item) => item !== existing);
                        this.queue.unshift(existing);
                    }
                }
                return existing.promise;
            }
        }

        let settled = false;
        let state = 'pending';
        let deadlineTimer = null;
        let resolveRef;
        let rejectRef;
        const promise = new Promise((resolve, reject) => {
            resolveRef = resolve;
            rejectRef = reject;
        });

        const settle = (kind, value) => {
            if (settled) return;
            settled = true;
            if (deadlineTimer) {
                clearTimeout(deadlineTimer);
                deadlineTimer = null;
            }

            const wasRunning = state === 'running';
            state = 'settled';
            this.queue = this.queue.filter((item) => item !== entry);
            if (entry.key !== null && entry.key !== undefined) {
                this.pendingByKey.delete(entry.key);
                this.runningByKey.delete(entry.key);
            }
            if (wasRunning) {
                this.running = Math.max(0, this.running - 1);
            }

            if (kind === 'resolve') {
                resolveRef(value);
            } else {
                rejectRef(value);
            }

            if (wasRunning) {
                this.processNext();
            }
        };

        const entry = {
            key,
            priority,
            cancelled: false,
            promise,
            run: async () => {
                if (settled) return;
                state = 'running';
                if (entry.key !== null && entry.key !== undefined) {
                    this.pendingByKey.delete(entry.key);
                    this.runningByKey.set(entry.key, entry);
                }
                if (entry.cancelled) {
                    settle('reject', new Error('cancelled'));
                    return;
                }
                try {
                    const result = await fn();
                    settle('resolve', result);
                } catch (e) {
                    settle('reject', e);
                }
            },
            cancel: () => {
                entry.cancelled = true;
                settle('reject', new Error('cancelled'));
            }
        };

        if (Number.isFinite(deadlineMs) && deadlineMs > 0) {
            deadlineTimer = setTimeout(() => {
                entry.cancelled = true;
                settle('reject', createDeadlineError(deadlineMs));
            }, deadlineMs);
        }

        if (this.queue.length >= this.maxPending) {
            const dropped = priority === 'high' ? this.queue.pop() : this.queue.shift();
            if (dropped) dropped.cancel();
        }

        if (priority === 'high') {
            this.queue.unshift(entry);
        } else {
            this.queue.push(entry);
        }
        if (entry.key !== null && entry.key !== undefined) {
            this.pendingByKey.set(entry.key, entry);
        }
        this.processNext();
        return promise;
    }

    clearPending() {
        this.queue.forEach((entry) => entry.cancel());
        this.queue = [];
        this.pendingByKey.clear();
    }

    cancelByKey(key) {
        if (key === null || key === undefined) return false;
        const entry = this.pendingByKey.get(key) || this.runningByKey.get(key);
        if (!entry) return false;
        this.queue = this.queue.filter((item) => item !== entry);
        entry.cancel();
        return true;
    }

    processNext() {
        while (this.running < this.maxConcurrent && this.queue.length > 0) {
            const task = this.queue.shift();
            this.running++;
            task.run();
        }
    }
}

// Global request queue for image fetching (limit concurrent requests)
const imageQueue = new RequestQueue(3, 100);
// Visible picture-search results share a small queue without occupying preview slots.
const searchImageQueue = new RequestQueue(2, 100);
// Dedicated queue for card thumbnails — separate from imageQueue to avoid starvation
const thumbnailQueue = new RequestQueue(6, 100);
// Timeline thumbnails should load in parallel to avoid long UI delays after pan/zoom
const timelineImageQueue = new RequestQueue(20, 800);
const detailQueue = new RequestQueue(3, 100);

const imageRequestKey = (prefix, id, path) => {
    if (id !== null && id !== undefined && id !== '') return `${prefix}:id:${id}`;
    if (path) return `${prefix}:path:${path}`;
    return null;
};

/**
 * 初始化凭据管理器 - 应在应用启动时调用
 */
export const initializeCredentials = async () => {
    try {
        const result = await invoke('credential_initialize');
        return result;
    } catch (e) {
        console.error("Failed to initialize credentials", e);
        throw e;
    }
};

/**
 * 请求用户验证（Windows Hello PIN）
 * @deprecated 使用 auth_api.js 中的 requestAuth
 */
export const verifyUser = async () => {
    return requestAuth();
};

/**
 * 获取时间线数据 - 直接从 Rust 存储层获取
 * 需要认证才能访问
 */
const invokeTimelineRead = async (command, params, signal) => {
    return withAuth(async () => {
        const aborted = () => new DOMException('Timeline request cancelled', 'AbortError');
        if (signal?.aborted) throw aborted();
        const requestId = crypto.randomUUID();
        const cancel = () => {
            void withAuth(() => invoke('storage_cancel_timeline', { requestId }))
                .catch((error) => console.warn('[Timeline] Cancellation failed:', error));
        };
        signal?.addEventListener('abort', cancel, { once: true });
        try {
            const records = await invoke(command, { ...params, requestId });
            if (signal?.aborted) throw aborted();
            return records || [];
        } catch (error) {
            if (signal?.aborted || String(error).includes('TIMELINE_CANCELLED')) throw aborted();
            throw error;
        } finally {
            signal?.removeEventListener('abort', cancel);
        }
    });
};

export const getTimeline = async (startTime, endTime, maxRecords = null, { signal, includeDetails, sampleBucketMs } = {}) => {
    const params = { startTime, endTime };
    if (maxRecords !== null) params.maxRecords = maxRecords;
    if (includeDetails !== undefined) params.includeDetails = includeDetails;
    if (sampleBucketMs !== undefined) params.sampleBucketMs = sampleBucketMs;
    return invokeTimelineRead('storage_get_timeline', params, signal);
};

export const getTimelineDetails = async (ids, { signal } = {}) => {
    return invokeTimelineRead('storage_get_timeline_details', { ids }, signal);
};

/** [ID, Unix milliseconds] pairs, including the range neighbours. */
export const getTimelineIndex = async (startTimeMs, endTimeMs, { signal, sampleBucketMs } = {}) => {
    const params = { startTimeMs, endTimeMs };
    if (sampleBucketMs !== undefined) params.sampleBucketMs = sampleBucketMs;
    return invokeTimelineRead('storage_get_timeline_index', params, signal);
};

/** Usage coverage and active intervals, with a shared process dictionary. */
export const getTimelineUsage = async (startTimeMs, endTimeMs, { signal } = {}) => {
    return invokeTimelineRead('storage_get_timeline_usage', {
        startTimeMs: Math.floor(startTimeMs), endTimeMs: Math.ceil(endTimeMs),
    }, signal);
};

/** Resolve against the full history, including screenshots omitted by sampling. */
export const getTimelineNearest = async (timeMs, { signal, maxDistanceMs, atOrBefore } = {}) => {
    const params = { timeMs };
    if (maxDistanceMs !== undefined) params.maxDistanceMs = maxDistanceMs;
    if (atOrBefore) params.atOrBefore = true;
    const records = await invokeTimelineRead('storage_get_timeline_nearest', params, signal);
    return records?.[0] || null;
};

/**
 * Get timeline snapshot density bucket counts.
 * @param {number} bucketOffsetMs Offset in ms to align bucket boundaries with local timezone.
 */
export const getTimelineDensity = async (startTime, endTime, bucketMs, bucketOffsetMs = 0) => {
    return withAuth(async () => {
        const buckets = await invoke('storage_get_timeline_density', {
            startTime,
            endTime,
            bucketMs,
            bucketOffsetMs,
        });
        return buckets || [];
    });
};

/**
 * 获取图片 - 直接从 Rust 存储层获取
 * 需要认证才能访问
 */
export const fetchImage = async (id, path = null) => {
    const key = imageRequestKey('image', id, path);
    // Use queue to limit concurrent image requests
    return imageQueue.enqueue(async () => {
        return withAuth(async () => {
            // 优先使用 Rust 存储层
            const response = await invoke('storage_get_image', { id, path });
            if (response && response.status === 'success' && response.data) {
                return `data:${response.mime_type || 'image/png'};base64,${response.data}`;
            }
            return null;
        });
    }, { priority: 'high', key, deadlineMs: REQUEST_DEADLINES.imageMs });
};

/** Load an original for a visible search result; retain the slot until IPC settles. */
export const fetchSearchImage = async (id, path = null, { signal } = {}) => {
    const checkCancelled = () => {
        if (signal?.aborted) throw new DOMException('Image request cancelled', 'AbortError');
    };
    checkCancelled();
    return searchImageQueue.enqueue(async () => {
        checkCancelled();
        return withAuth(async () => {
            checkCancelled();
            const response = await invoke('storage_get_image', { id, path });
            checkCancelled();
            if (response?.status === 'success' && response.data) {
                return `data:${response.mime_type || 'image/png'};base64,${response.data}`;
            }
            return null;
        });
    });
};

/**
 * 时间线缩略图专用获取（低优先级，使用 thumbnail API）
 */
export const fetchTimelineImage = async (id, path = null, options = {}) => {
    const { priority = 'normal', key = null, deadlineMs = REQUEST_DEADLINES.timelineImageMs } = options || {};
    return timelineImageQueue.enqueue(async () => {
        return withAuth(async () => {
            try {
                const response = await invoke('storage_get_thumbnail', { id, path });
                if (response && response.status === 'success' && response.data) {
                    return `data:${response.mime_type || 'image/jpeg'};base64,${response.data}`;
                }
                return null;
            } catch (err) {
                const message = err?.toString?.() || String(err);
                if (message.includes('Image not found')) {
                    const notFound = new Error('not_found');
                    notFound.code = 'not_found';
                    throw notFound;
                }
                throw err;
            }
        });
    }, { priority, key, deadlineMs });
};

export const clearTimelineImageQueue = () => {
    timelineImageQueue.clearPending();
};

/**
 * 通用缩略图获取（用于搜索结果等卡片展示）
 */
export const fetchThumbnail = async (id, path = null) => {
    const key = imageRequestKey('thumb', id, path);
    return thumbnailQueue.enqueue(async () => {
        return withAuth(async () => {
            const response = await invoke('storage_get_thumbnail', { id, path });
            if (response && response.status === 'success' && response.data) {
                return `data:${response.mime_type || 'image/jpeg'};base64,${response.data}`;
            }
            return null;
        });
    }, { priority: 'normal', key, deadlineMs: REQUEST_DEADLINES.thumbnailMs });
};

/**
 * 批量获取缩略图（单次 IPC 往返）
 * @param {number[]} ids - 截图 ID 列表
 * @returns {Promise<Object>} { [id]: dataUrl }
 */
export const fetchThumbnailBatch = async (ids, { signal, cachedOnly } = {}) => {
    return withAuth(async () => {
        const aborted = () => new DOMException('Thumbnail request cancelled', 'AbortError');
        if (signal?.aborted) throw aborted();
        const params = { ids };
        if (cachedOnly !== undefined) params.cachedOnly = cachedOnly;
        const response = await invoke('storage_batch_get_thumbnails', params);
        if (signal?.aborted) throw aborted();
        if (!response?.results) return {};
        const mapped = {};
        for (const [id, entry] of Object.entries(response.results)) {
            if (entry.status === 'success' && entry.data) {
                mapped[id] = `data:${entry.mime_type || 'image/jpeg'};base64,${entry.data}`;
            }
        }
        return mapped;
    });
};

export const cancelTimelineImageRequest = (key) => {
    timelineImageQueue.cancelByKey(key);
};

/**
 * 搜索截图
 * @param {string} query - 搜索查询
 * @param {string} mode - 'ocr' 使用 Rust 存储, 'nl' 使用 Rust CLIP 搜索
 * @param {object} options - 搜索选项
 * 需要认证才能访问
 */
export const searchScreenshots = async (query, mode = 'ocr', options = {}) => {
    const {
        limit = 20,
        offset = 0,
        processNames = [],
        categories = [],
        startTime = null,
        endTime = null,
        includeOcr = true,
        sortOrder = 'relevance',
        fuzzy = true
    } = options || {};
    
    return withAuth(async () => {
        // Natural-language image search is served directly by Rust.
        throwIfSearchAborted(options.signal);
        if (mode === 'nl') {
            const requestId = options.signal ? crypto.randomUUID() : null;
            const cancel = () => {
                void invoke('monitor_cancel_search_nl', { requestId }).catch(() => {});
            };
            options.signal?.addEventListener('abort', cancel, { once: true });
            try {
                throwIfSearchAborted(options.signal);
                const response = await invoke('monitor_search_nl', {
                    query,
                    limit,
                    offset,
                    processNames,
                    ...(categories.length ? { categories } : {}),
                    startTime,
                    endTime,
                    fuzzy,
                    ...(includeOcr === false ? { includeOcr: false } : {}),
                    ...(sortOrder !== 'relevance' ? { sortOrder } : {}),
                    ...(requestId ? { requestId } : {}),
                });
                throwIfSearchAborted(options.signal);
                if (response.error) {
                    throw new Error(response.error);
                }
                return response.results || [];
            } catch (error) {
                throwIfSearchAborted(options.signal);
                throw error;
            } finally {
                options.signal?.removeEventListener('abort', cancel);
            }
        }
        
        // OCR/文本搜索使用 Rust 存储层
        const results = await invoke('storage_search', {
            query: query,
            limit: limit,
            offset: offset,
            fuzzy: fuzzy,
            processNames: processNames.length > 0 ? processNames : null,
            categories: categories.length > 0 ? categories : null,
            startTime: startTime,
            endTime: endTime
        });
        throwIfSearchAborted(options.signal);
        return results || [];
    });
};

/**
 * 着陆区的最近截图。
 *
 * 与 searchScreenshots('') 分开是有原因的：空查询会落进搜索的回退路径，
 * 那条路径连接 ocr_results，数的是文本块而不是截图，而且排序键跨两张表用不上
 * 索引。详见 storage/screenshot_reader.rs::ScreenshotReader::recent。
 *
 * @param {number} [limit] 取多少条，交给调用方折叠采样后再展示
 * @returns {Promise<object[]>} 按时间倒序的截图列表，失败时返回空数组
 */
export const listRecentScreenshots = async (limit = 60) => {
    try {
        return await withAuth(async () => {
            const records = await invoke('storage_list_recent_screenshots', { limit });
            return records || [];
        });
    } catch (e) {
        console.error('Failed to list recent screenshots', e);
        return [];
    }
};

export const listProcesses = async () => {
    try {
        return await withAuth(async () => {
            const processes = await invoke('storage_list_processes');
            return processes || [];
        });
    } catch (e) {
        console.error('Failed to list processes', e);
        return [];
    }
};

export const getProcessStorageStats = async () => {
    try {
        return await withAuth(async () => {
            const stats = await invoke('storage_get_process_stats');
            return stats || [];
        });
    } catch (e) {
        console.error('Failed to get process storage stats', e);
        return [];
    }
};

export const getProcessMonthlyThumbnails = async (processName, page = 0, pageSize = 60, timeZone = null) => {
    return withAuth(async () => {
        const response = await invoke('storage_get_process_monthly_thumbnails', {
            processName,
            page,
            pageSize,
            timeZone,
        });
        return response || null;
    });
};

export const softDeleteProcessMonth = async (processName, month = null, timeZone = null) => {
    return withAuth(async () => {
        const response = await invoke('storage_soft_delete', {
            processName,
            month,
            timeZone,
        });
        return response;
    });
};

export const softDeleteScreenshots = async (screenshotIds = []) => {
    return withAuth(async () => {
        const response = await invoke('storage_soft_delete_screenshots', {
            screenshotIds,
        });
        return response;
    });
};

let deleteQueueStatusRequest = null;
let lastDeleteQueueStatus = { pending_screenshots: 0, pending_ocr: 0, running: false };

export const getSoftDeleteQueueStatus = () => {
    if (deleteQueueStatusRequest) return deleteQueueStatusRequest;
    deleteQueueStatusRequest = Promise.resolve()
        .then(() => withAuth(() => invoke('storage_get_delete_queue_status')))
        .then(status => {
            if (status) lastDeleteQueueStatus = status;
            return lastDeleteQueueStatus;
        })
        .catch(error => {
            if (!String(error).includes('MAINTENANCE_IN_PROGRESS')) {
                console.warn('Failed to get soft delete queue status', error);
            }
            return lastDeleteQueueStatus;
        })
        .finally(() => { deleteQueueStatusRequest = null; });
    return deleteQueueStatusRequest;
};

export const getScreenshotDetails = async (id, path = null, { fresh = false } = {}) => {
    // Mutation events must not reuse a read started before the change. Leave
    // fresh reads unkeyed so they also cannot replace ordinary dedupe entries.
    const key = fresh ? null : imageRequestKey('detail', id, path);
    try {
        const response = await detailQueue.enqueue(
            () => withAuth(() => invoke('storage_get_screenshot_details', { id, path })),
            { priority: 'high', key, deadlineMs: REQUEST_DEADLINES.detailMs }
        );
        if (response?.error) {
            console.error("Details error:", response.error);
            return { error: response.error };
        }
        return response;
    } catch (e) {
        console.error("Failed to fetch details", e);
        return { error: e.toString() };
    }
};

export const saveEditedScreenshot = (screenshotId, expectedImageHash, imageData) => withAuth(
    () => invoke('storage_save_edited_screenshot', { screenshotId, expectedImageHash, imageData })
);

export const retryEditedScreenshotOcr = (screenshotId, expectedImageHash) => withAuth(
    () => invoke('storage_retry_edited_screenshot_ocr', { screenshotId, expectedImageHash })
);

export const resumeOfficeDocument = async (screenshotId) => {
    if (!screenshotId) throw new Error('A screenshot id is required');
    return withAuth(() => invoke('office_resume_document', { screenshotId }));
};

export const getMonitorFilters = (authOptions = { promptMode: 'defer' }) => {
    return withAuth(() => invoke('monitor_get_filters'), authOptions);
};

export const updateMonitorFilters = async (filters, authOptions = { autoPrompt: true }) => {
    return withAuth(async () => {
        try {
            const response = await invoke('monitor_update_filters', { filters });
            if (response?.error) {
                const err = new Error(response.error);
                if (response.error === 'unknown command') {
                    err.code = 'unsupported';
                }
                throw err;
            }
            return response;
        } catch (e) {
            console.error("Failed to update monitor filters", e);
            throw e;
        }
    }, authOptions);
};

export const deleteScreenshot = async (screenshotId) => {
    return withAuth(async () => {
        try {
            const response = await invoke('storage_delete_screenshot', {
                screenshotId
            });
            if (response?.error) {
                throw new Error(response.error);
            }
            return response;
        } catch (e) {
            console.error("Failed to delete screenshot", e);
            throw e;
        }
    }, { autoPrompt: true });
};

export const deleteRecordsByTimeRange = async (minutes, centerTimestamp = null) => {
    return withAuth(async () => {
        try {
            const now = centerTimestamp || Date.now();
            let startTime, endTime;
            
            if (minutes === 'today') {
                // Delete all records from today (start of day to now)
                const today = new Date();
                today.setHours(0, 0, 0, 0);
                startTime = today.getTime();
                endTime = Date.now();
            } else {
                // Delete records within the specified minutes
                const rangeMs = minutes * 60 * 1000;
                startTime = now - rangeMs;
                endTime = now;
            }
            
            const response = await invoke('storage_delete_by_time_range', {
                startTime,
                endTime
            });
            if (response?.error) {
                throw new Error(response.error);
            }
            return response;
        } catch (e) {
            console.error("Failed to delete records by time range", e);
            throw e;
        }
    }, { autoPrompt: true });
};

// ==================== 数据迁移 API ====================

/**
 * 列出所有未加密的明文截图文件
 * @returns {Promise<string[]>} 明文文件路径列表
 */
export const listPlaintextFiles = async () => {
    try {
        const files = await withAuth(() => invoke('storage_list_plaintext_files'));
        return files || [];
    } catch (e) {
        console.error("Failed to list plaintext files", e);
        return [];
    }
};

/**
 * 迁移所有明文截图文件（加密并删除原文件）
 * 需要认证
 * @returns {Promise<{total_files: number, migrated: number, skipped: number, errors: string[]}>}
 */
export const migratePlaintextFiles = async () => {
    return withAuth(async () => {
        const result = await invoke('storage_migrate_plaintext');
        return result;
    });
};

/**
 * 删除所有明文截图文件（不迁移，直接删除）
 * 需要认证
 * @returns {Promise<{status: string, deleted: number}>}
 */
export const deletePlaintextFiles = async () => {
    return withAuth(async () => {
        const result = await invoke('storage_delete_plaintext');
        return result;
    });
};

export const computeLinkScores = async (links) => {
    return await invoke('storage_compute_link_scores', { links });
};

// ==================== 分类相关 ====================

export const updateScreenshotCategory = async (screenshotId, category) => {
    return await withAuth(() => invoke('storage_update_category', {
        screenshotId,
        category,
    }), { autoPrompt: true });
};

export const getCategoriesFromDb = async () => {
    try {
        return await withAuth(() => invoke('storage_get_categories_from_db'));
    } catch (e) {
        console.error('Failed to get categories from db', e);
        return [];
    }
};

export const batchGetCategories = async (imageHashes) => {
    try {
        return await withAuth(() => invoke('storage_batch_get_categories', { imageHashes }));
    } catch (e) {
        console.error('Failed to batch get categories', e);
        return {};
    }
};

export const classifyDebug = async ({ title = '', ocrText = '', processName = '' } = {}) => {
    const response = await withAuth(() => invoke('monitor_classify_debug', {
        title,
        ocrText,
        processName,
    }), { autoPrompt: true });
    if (response?.error) {
        throw new Error(response.error);
    }
    return response;
};

export const removeLocalAnchorsByProcess = async (category, processName) => {
    const response = await withAuth(() => invoke('monitor_remove_local_anchors_by_process', {
        category,
        processName,
    }), { autoPrompt: true });
    if (response?.error) {
        throw new Error(response.error);
    }
    return response;
};

const ACTIVE_SMART_CLUSTER_PHASES = new Set([
    'queued', 'running', 'waiting', 'stopping', 'retrying',
]);

export const normalizeSmartClusterWorkerStatus = (response = {}) => {
    const phase = response.phase
        || (response.is_force_running ? 'running' : 'idle');
    return {
        pending_count: Number(response.pending_count || 0),
        running: !!response.is_running,
        forceRunning: !!response.is_force_running,
        manualActive: response.manual_active !== undefined
            ? !!response.manual_active
            : ACTIVE_SMART_CLUSTER_PHASES.has(phase),
        phase,
        total: Number(response.total || 0),
        processed: Number(response.processed || 0),
        schedulerStatus: response.scheduler_status || null,
        failureCount: Number(response.failure_count || 0),
        failureKind: response.failure_kind || null,
        lastError: response.last_error || null,
        nextRetryAtMs: response.next_retry_at_ms ? Number(response.next_retry_at_ms) : null,
        // M2.5 step 6: clusters the Rust scorer refused to score because
        // their stored threshold came from the retired Python scorer and
        // could not be re-derived from the saved calibration examples.
        // Keep the default for older status payloads that lack this field.
        unverifiableThresholds: Number(response.unverifiable_thresholds || 0),
    };
};

export const getSmartClusterWorkerStatus = async () => {
    return withAuth(async () => {
        try {
            const response = await invoke('monitor_smart_cluster_worker_status');
            if (response?.error) {
                return normalizeSmartClusterWorkerStatus();
            }
            return normalizeSmartClusterWorkerStatus(response);
        } catch {
            return normalizeSmartClusterWorkerStatus();
        }
    });
};

export const getBackgroundIndexProgress = async () => {
    try {
        const response = await invoke('get_background_index_progress');
        return response?.error ? null : response;
    } catch (e) {
        console.warn('Failed to get background index progress', e);
        return null;
    }
};

export const getIndexHealth = async () => {
    return withAuth(
        () => invoke('storage_get_index_health'),
        { promptMode: 'defer' },
    );
};

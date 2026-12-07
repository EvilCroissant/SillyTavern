import { Worker } from 'node:worker_threads';

// A single parser serves the entire process. Priority reads wait at most for the
// current card, while bulk requests supply their next card only as a slot frees.
let worker;
let active;
const priorityQueue = [];
const bulkQueue = [];

function finish(error, result) {
    const job = active;
    active = undefined;
    if (error) job?.reject(error);
    else job?.resolve(result);
    dispatch();
}

function createWorker() {
    const instance = new Worker(new URL('./character-worker-thread.js', import.meta.url), {
        execArgv: process.execArgv.filter(arg => !arg.startsWith('--input-type') && !arg.startsWith('--inspect')),
    });
    instance.on('message', ({ error, ...result }) => {
        if (worker === instance) finish(error, result);
    });
    const fail = (error) => {
        if (worker !== instance) return;
        worker = undefined;
        error.characterWorkerUnavailable = true;
        active?.reject(error);
        active = undefined;
        for (const job of [...priorityQueue.splice(0), ...bulkQueue.splice(0)]) job.reject(error);
        console.error('Character summary worker:', error);
    };
    instance.on('error', fail);
    instance.on('exit', code => fail(new Error(`Character summary worker exited (${code})`)));
    return instance;
}

function dispatch() {
    if (active) return;
    const job = priorityQueue.shift() ?? bulkQueue.shift();
    if (!job) {
        worker?.unref();
        return;
    }
    active = job;
    try {
        worker ??= createWorker();
        worker.ref();
        worker.postMessage(job.data);
    } catch (error) {
        error.characterWorkerUnavailable = true;
        finish(error);
    }
}

export function characterWorker(data, priority) {
    return new Promise((resolve, reject) => {
        (priority ? priorityQueue : bulkQueue).push({ data, resolve, reject });
        dispatch();
    });
}

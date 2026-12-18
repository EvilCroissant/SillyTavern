import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';

import express from 'express';
import sanitize from 'sanitize-filename';
import { sync as writeFileAtomicSync } from 'write-file-atomic';
import _ from 'lodash';

import { minimumIndexedChatSize, readChatPreview } from '../chat-line-index.js';
import validateAvatarUrlMiddleware from '../middleware/validateFileName.js';
import {
    getConfigValue,
    getUniqueName,
    humanizedDateTime,
    tryParse,
    generateTimestamp,
    removeOldBackupsAsync,
    formatBytes,
    tryWriteFileAsync,
    tryDeleteFileAsync,
    readFirstLine,
    isPathUnderParent,
    mapWithConcurrency,
    sanitizeFileName,
} from '../util.js';

const isBackupEnabled = !!getConfigValue('backups.chat.enabled', true, 'boolean');
const maxTotalChatBackups = Number(getConfigValue('backups.chat.maxTotalBackups', -1, 'number'));
const throttleInterval = Number(getConfigValue('backups.chat.throttleInterval', 10_000, 'number'));
const checkIntegrity = !!getConfigValue('backups.chat.checkIntegrity', true, 'boolean');
const chatScanConcurrency = 8;
const chatReadBlockSize = 512 * 1024;

export const CHAT_BACKUPS_PREFIX = 'chat_';
const PRE_OVERWRITE_BACKUPS_PREFIX = 'chat_pre_overwrite_';

/**
 * Builds a stable filename key for a chat's backups.
 * Non-ASCII characters are replaced with underscores, so names such as CJK ones
 * would all collapse to the same key and share one backup quota. A short hash of
 * the raw name keeps those keys distinct while ASCII names stay unchanged (#5780).
 * @param {string} name The name of the chat.
 * @returns {string} Sanitized filename key for the backup files.
 */
export function getBackupKey(name) {
    const sanitized = sanitize(name).replace(/[^a-z0-9]/gi, '_').toLowerCase();
    if (/[^\x20-\x7E]/.test(name)) {
        const hash = crypto.createHash('sha256').update(name).digest('hex').slice(0, 8);
        return `${sanitized}_${hash}`;
    }
    return sanitized;
}

/**
 * Saves a chat to the backups directory.
 * @param {string} directory The user's backup directory.
 * @param {string} name The name of the chat.
 * @param {string|Buffer} data The serialized chat to save.
 * @param {string} backupPrefix The file prefix. Typically CHAT_BACKUPS_PREFIX.
 * @returns
 */
async function backupChat(directory, name, data, backupPrefix = CHAT_BACKUPS_PREFIX) {
    const isPreOverwrite = backupPrefix === PRE_OVERWRITE_BACKUPS_PREFIX;
    try {
        if (!isBackupEnabled) { return; }
        if (!fs.existsSync(directory)) {
            console.error(`The chat couldn't be backed up because no directory exists at ${directory}!`);
        }
        name = getBackupKey(name);

        await queueBackupDirectory(directory, async () => {
            const timestamp = generateTimestamp();
            const backupId = isPreOverwrite ? `${timestamp}-${crypto.randomUUID()}` : timestamp;
            const backupFile = path.join(directory, `${backupPrefix}${name}_${backupId}.jsonl`);

            await tryWriteFileAsync(backupFile, data);
            await removeOldBackupsAsync(directory, `${backupPrefix}${name}_`);
            if (isNaN(maxTotalChatBackups) || maxTotalChatBackups < 0) {
                return;
            }
            await removeOldBackupsAsync(directory, backupPrefix, maxTotalChatBackups);
        });
    } catch (err) {
        console.error(`Could not backup chat for ${name}`, err);
        if (isPreOverwrite) throw err;
    }
}

/**
 * @type {Map<string, import('lodash').DebouncedFunc<typeof backupChat>>}
 */
const backupFunctions = new Map();

/**
 * Gets a backup function for a user and chat.
 * Throttling is keyed per user and chat so that rapid saves in one chat cannot
 * swallow the throttled backup of another chat saved in the same window.
 * @param {string} handle User handle
 * @param {string} name The name of the chat, as passed to backupChat
 * @returns {typeof backupChat} Backup function
 */
function getBackupFunction(handle, name) {
    const key = `${handle} ${name}`;
    if (!backupFunctions.has(key)) {
        backupFunctions.set(key, _.throttle(backupChat, throttleInterval, { leading: true, trailing: true }));
    }
    return backupFunctions.get(key) || (() => { });
}

/**
 * Gets a preview message from a chat message string.
 * @param {string} [lastMessage] - The message to truncate
 * @returns {string} A truncated preview of the last message or empty string if no messages
 */
function getPreviewMessage(lastMessage) {
    const strlen = 400;

    if (!lastMessage) {
        return '';
    }

    return lastMessage.length > strlen
        ? '...' + lastMessage.substring(lastMessage.length - strlen)
        : lastMessage;
}

/**
 * Flushes pending throttled chat backups before a graceful process shutdown.
 * @returns {Promise<void>}
 */
export async function flushChatBackups() {
    const results = await Promise.allSettled([...backupFunctions.values()].map((func) => Promise.resolve().then(() => func.flush())));
    for (const result of results) {
        if (result.status === 'rejected') {
            console.error('Could not flush chat backup', result.reason);
        }
    }
}

/** @type {Map<string, Promise<void>>} */
const chatSaveQueues = new Map();

/** @type {Map<string, Promise<void>>} */
const backupDirectoryQueues = new Map();

/**
 * Runs an operation after earlier operations for the same resource complete.
 * @param {Map<string, Promise<void>>} queues Resource-specific operation queues
 * @param {string} queueKey Resource key
 * @param {() => Promise<void>} operation Operation to run
 * @returns {Promise<void>}
 */
function queueOperation(queues, queueKey, operation) {
    const previous = queues.get(queueKey) ?? Promise.resolve();
    const current = previous.catch(() => { }).then(operation);
    queues.set(queueKey, current);

    void current.then(
        () => {
            if (queues.get(queueKey) === current) {
                queues.delete(queueKey);
            }
        },
        () => {
            if (queues.get(queueKey) === current) {
                queues.delete(queueKey);
            }
        },
    );

    return current;
}

/**
 * Serializes the integrity check and write for one chat file while allowing unrelated chats to save in parallel.
 * @param {string} filePath Target chat file path
 * @param {() => Promise<void>} operation Save operation
 * @returns {Promise<void>}
 */
function queueChatSave(filePath, operation) {
    return queueOperation(chatSaveQueues, path.resolve(filePath), operation);
}

/**
 * Serializes backup writes and quota cleanup per backup directory.
 * @param {string} directory Backup directory path
 * @param {() => Promise<void>} operation Backup operation
 * @returns {Promise<void>}
 */
function queueBackupDirectory(directory, operation) {
    return queueOperation(backupDirectoryQueues, path.resolve(directory), operation);
}

/**
 * Imports a chat from Ooba's format.
 * @param {string} userName User name
 * @param {string} characterName Character name
 * @param {object} jsonData JSON data
 * @returns {string} Chat data
 */
function importOobaChat(userName, characterName, jsonData) {
    /** @type {object[]} */
    const chat = [{
        chat_metadata: {},
        user_name: 'unused',
        character_name: 'unused',
    }];

    for (const arr of jsonData.data_visible) {
        if (arr[0]) {
            const userMessage = {
                name: userName,
                is_user: true,
                send_date: new Date().toISOString(),
                mes: arr[0],
                extra: {},
            };
            chat.push(userMessage);
        }
        if (arr[1]) {
            const charMessage = {
                name: characterName,
                is_user: false,
                send_date: new Date().toISOString(),
                mes: arr[1],
                extra: {},
            };
            chat.push(charMessage);
        }
    }

    return chat.map(obj => JSON.stringify(obj)).join('\n');
}

/**
 * Imports a chat from Agnai's format.
 * @param {string} userName User name
 * @param {string} characterName Character name
 * @param {object} jsonData Chat data
 * @returns {string} Chat data
 */
function importAgnaiChat(userName, characterName, jsonData) {
    /** @type {object[]} */
    const chat = [{
        chat_metadata: {},
        user_name: 'unused',
        character_name: 'unused',
    }];

    for (const message of jsonData.messages) {
        const isUser = !!message.userId;
        chat.push({
            name: isUser ? userName : characterName,
            is_user: isUser,
            send_date: new Date().toISOString(),
            mes: message.msg,
            extra: {},
        });
    }

    return chat.map(obj => JSON.stringify(obj)).join('\n');
}

/**
 * Imports a chat from CAI Tools format.
 * @param {string} userName User name
 * @param {string} characterName Character name
 * @param {object} jsonData JSON data
 * @returns {string[]} Converted data
 */
function importCAIChat(userName, characterName, jsonData) {
    /**
     * Converts the chat data to suitable format.
     * @param {object} history Imported chat data
     * @returns {object[]} Converted chat data
     */
    function convert(history) {
        const starter = {
            chat_metadata: {},
            user_name: 'unused',
            character_name: 'unused',
        };

        const historyData = history.msgs.map((msg) => ({
            name: msg.src.is_human ? userName : characterName,
            is_user: msg.src.is_human,
            send_date: new Date().toISOString(),
            mes: msg.text,
            extra: {},
        }));

        return [starter, ...historyData];
    }

    return (jsonData.histories.histories ?? []).map(history => convert(history).map(obj => JSON.stringify(obj)).join('\n'));
}

/**
 * Imports a chat from Kobold Lite format.
 * @param {string} _userName User name
 * @param {string} _characterName Character name
 * @param {object} data JSON data
 * @returns {string} Chat data
 */
function importKoboldLiteChat(_userName, _characterName, data) {
    const inputToken = '{{[INPUT]}}';
    const outputToken = '{{[OUTPUT]}}';

    /** @type {function(string): object} */
    function processKoboldMessage(msg) {
        const isUser = msg.includes(inputToken);
        return {
            name: isUser ? userName : characterName,
            is_user: isUser,
            mes: msg.replaceAll(inputToken, '').replaceAll(outputToken, '').trim(),
            send_date: new Date().toISOString(),
            extra: {},
        };
    }

    // Create the header
    const userName = String(data.savedsettings.chatname);
    const characterName = String(data.savedsettings.chatopponent).split('||$||')[0];
    const header = {
        chat_metadata: {},
        user_name: 'unused',
        character_name: 'unused',
    };
    // Format messages
    const formattedMessages = data.actions.map(processKoboldMessage);
    // Add prompt if available
    if (data.prompt) {
        formattedMessages.unshift(processKoboldMessage(data.prompt));
    }
    // Combine header and messages
    const chatData = [header, ...formattedMessages];
    return chatData.map(obj => JSON.stringify(obj)).join('\n');
}

/**
 * Flattens `msg` and `swipes` data from Chub Chat format.
 * Only changes enough to make it compatible with the standard chat serialization format.
 * @param {string} userName User name
 * @param {string} characterName Character name
 * @param {string[]} lines serialised JSONL data
 * @returns {string} Converted data
 */
function flattenChubChat(userName, characterName, lines) {
    function flattenSwipe(swipe) {
        return swipe.message ? swipe.message : swipe;
    }

    function convert(line) {
        const lineData = tryParse(line);
        if (!lineData) return line;

        if (lineData.mes && lineData.mes.message) {
            lineData.mes = lineData?.mes.message;
        }

        if (lineData?.swipes && Array.isArray(lineData.swipes)) {
            lineData.swipes = lineData.swipes.map(swipe => flattenSwipe(swipe));
        }

        return JSON.stringify(lineData);
    }

    return (lines ?? []).map(convert).join('\n');
}

/**
 * Removes stored /inject filters from the metadata header of a JSONL chat file.
 * The injections themselves are kept; an imported chat starts without filters
 * until they are set again by running /inject in this installation.
 * @param {string} data JSONL chat file contents
 * @returns {string} Chat file contents without stored inject filters
 */
export function removeInjectFilters(data) {
    const newlineIndex = data.indexOf('\n');
    const headerLine = newlineIndex === -1 ? data : data.slice(0, newlineIndex);
    const rest = newlineIndex === -1 ? '' : data.slice(newlineIndex);
    const header = tryParse(headerLine);
    const injects = header?.chat_metadata?.script_injects;

    if (!_.isPlainObject(injects)) {
        return data;
    }

    let changed = false;
    for (const inject of Object.values(injects)) {
        if (_.isPlainObject(inject) && Object.hasOwn(inject, 'filter')) {
            delete inject.filter;
            changed = true;
        }
    }

    return changed ? JSON.stringify(header) + rest : data;
}

/**
 * Imports a chat from RisuAI format.
 * @param {string} userName User name
 * @param {string} characterName Character name
 * @param {object} jsonData Imported chat data
 * @returns {string} Chat data
 */
function importRisuChat(userName, characterName, jsonData) {
    /** @type {object[]} */
    const chat = [{
        chat_metadata: {},
        user_name: 'unused',
        character_name: 'unused',
    }];

    for (const message of jsonData.data.message) {
        const isUser = message.role === 'user';
        chat.push({
            name: message.name ?? (isUser ? userName : characterName),
            is_user: isUser,
            send_date: new Date(Number(message.time ?? Date.now())).toISOString(),
            mes: message.data ?? '',
            extra: {},
        });
    }

    return chat.map(obj => JSON.stringify(obj)).join('\n');
}

/**
 * Checks if the chat being saved has the same integrity as the one being loaded.
 * @param {string} filePath Path to the chat file
 * @param {string|undefined} integritySlug Integrity slug from the incoming chat
 * @param {import('node:fs').BigIntStats | undefined} before File observed before the header read
 * @returns {Promise<boolean>} Whether the chat is intact
 */
async function checkChatIntegrity(filePath, integritySlug, before) {
    if (!before || before.size === 0n) {
        return true;
    }

    // Parse the first line of the chat file as JSON. Strip a UTF-8 BOM an external editor may have added.
    const firstLine = await readFirstLine(filePath);
    const jsonData = tryParse(String(firstLine ?? '').replace(/^\uFEFF/, ''));

    // If the first line of a non-empty file is not a JSON object, the file may be corrupted or truncated.
    // Fail the check so the client asks for an explicit overwrite confirmation instead of silently losing data.
    if (typeof jsonData !== 'object' || jsonData === null || Array.isArray(jsonData)) {
        console.warn(`File "${filePath}" is not empty, but its first line could not be parsed as a chat header. Overwriting it requires an explicit confirmation.`);
        return false;
    }

    const chatIntegrity = jsonData?.chat_metadata?.integrity;

    // If the chat has no integrity metadata, assume it's intact (legacy chats created before integrity checks existed)
    if (!chatIntegrity) {
        console.debug(`File "${filePath}" does not have integrity metadata matching "${integritySlug}". The integrity validation has been skipped.`);
        return true;
    }

    // Check if the integrity matches
    return chatIntegrity === integritySlug;
}

/**
 * @typedef {Object} ChatInfo
 * @property {string} [file_id] - The name of the chat file (without extension)
 * @property {string} [file_name] - The name of the chat file (with extension)
 * @property {string} [file_size] - The size of the chat file in a human-readable format
 * @property {number} [chat_items] - The number of chat items in the file
 * @property {string} [mes] - The last message in the chat
 * @property {number|string} [last_mes] - The timestamp of the last message
 * @property {object} [chat_metadata] - Additional chat metadata
 * @property {boolean} [match] - Whether the chat matches the search criteria
 */

/**
 * Reads the information from a chat file.
 * @param {string} pathToFile - Path to the chat file
 * @param {object} additionalData - Additional data to include in the result
 * @param {boolean} withMetadata - Whether to read chat metadata
 * @param {ChatMatchFunction|null} matcher - Optional function to match messages
 * @param {import('node:fs').Stats|null} fileStats - Optional pre-read file metadata
 * @returns {Promise<ChatInfo>}
 *
 * @typedef {(message: string) => boolean} ChatMatchFunction
 */
export async function getChatInfo(pathToFile, additionalData = {}, withMetadata = false, matcher = null, fileStats = null) {
    const parsedPath = path.parse(pathToFile);
    const hasMatcher = (typeof matcher === 'function');

    // A chat that is deleted while a scan is running is not an error: treat it like a corrupted chat and move on.
    const chatVanished = () => {
        console.warn('Chat file was deleted while it was being scanned:', pathToFile);
        return { match: false };
    };

    let stats = fileStats;
    if (!stats) {
        try {
            stats = await fs.promises.stat(pathToFile);
        } catch (error) {
            if (error.code === 'ENOENT') {
                return chatVanished();
            }
            throw error;
        }
    }

    const chatData = {
        match: false,
        file_id: parsedPath.name,
        file_name: parsedPath.base,
        file_size: formatBytes(stats.size),
        chat_items: 0,
        mes: '[The chat is empty]',
        last_mes: stats.mtimeMs,
        ...additionalData,
    };

    if (stats.size === 0) {
        return chatData;
    }

    const applyMetadata = line => {
        const jsonData = tryParse(line);
        if (jsonData && _.isObjectLike(jsonData.chat_metadata)) {
            chatData.chat_metadata = jsonData.chat_metadata;
        }
    };

    const finishPreview = (lastLine, itemCounter, matched) => {
        if (!lastLine) return chatData;

        chatData.match = matched;
        const jsonData = tryParse(lastLine);
        if (jsonData && (jsonData.name || jsonData.character_name || jsonData.chat_metadata)) {
            chatData.chat_items = itemCounter - 1;
            chatData.mes = jsonData.mes || '[The message is empty]';
            chatData.last_mes = jsonData.send_date || new Date(Math.round(stats.mtimeMs)).toISOString();
        } else {
            // Keep a degraded preview when an otherwise intact chat has a malformed tail.
            console.warn('Found an invalid or corrupted last line in a chat file:', pathToFile);
            chatData.chat_items = Math.max(itemCounter - 2, 0);
            chatData.mes = '[The message is empty]';
        }
        return chatData;
    };

    if (!hasMatcher && stats.size >= minimumIndexedChatSize) {
        try {
            const preview = await readChatPreview(pathToFile, withMetadata);
            if (preview) {
                if (withMetadata) applyMetadata(preview.firstLine);
                return finishPreview(preview.lastLine, preview.itemCounter, true);
            }
        } catch (error) {
            if (error.code === 'ENOENT') return chatVanished();
            throw error;
        }
    }

    return new Promise((res, rej) => {
        const fileStream = fs.createReadStream(pathToFile);

        // The file can still disappear between the stat above and the stream opening
        let readError;
        const recordError = error => { readError = error; };
        fileStream.on('error', recordError);

        const rl = readline.createInterface({
            input: fileStream,
            crlfDelay: Infinity,
        });

        // readline re-emits input stream errors; without a listener the emit throws
        rl.on('error', recordError);

        let lastLine;
        let itemCounter = 0;
        let hasAnyMatch = false;
        rl.on('line', (line) => {
            if (withMetadata && itemCounter === 0) {
                applyMetadata(line);
            }
            // Stop parsing messages for matching once all search terms have been found.
            if (hasMatcher && !hasAnyMatch && itemCounter > 0) {
                const jsonData = tryParse(line);
                if (jsonData) {
                    hasAnyMatch = matcher(jsonData.mes || '');
                }
            }
            itemCounter++;
            lastLine = line;
        });
        // Keep the caller's concurrency slot until the descriptor is closed.
        fileStream.on('close', () => {
            if (readError?.code === 'ENOENT') {
                res(chatVanished());
                return;
            }
            if (readError) {
                rej(readError);
                return;
            }
            res(finishPreview(lastLine, itemCounter, hasMatcher ? hasAnyMatch : true));
        });
    });
}

export const router = express.Router();

// https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Error
class IntegrityMismatchError extends Error {
    constructor(...params) {
        // Pass remaining arguments (including vendor specific ones) to parent constructor
        super(...params);
        // Maintains proper stack trace for where our error was thrown (non-standard)
        if (Error.captureStackTrace) {
            Error.captureStackTrace(this, IntegrityMismatchError);
        }
        this.date = new Date();
    }
}

/**
 * Tries to save the chat data to a file, performing an integrity check if required.
 * @param {Array} chatData The chat array to save.
 * @param {string} filePath Target file path for the data.
 * @param {boolean} skipIntegrityCheck If undefined, the chat's integrity will not be checked.
 * @param {string} handle The users handle, passed to getBackupFunction.
 * @param {string} cardName Passed to backupChat.
 * @param {string} backupDirectory Passed to backupChat.
 * @param {boolean} [isNewChat] The client just started this chat, so it must not replace a chat that has messages.
 */
export async function trySaveChat(chatData, filePath, skipIntegrityCheck = false, handle, cardName, backupDirectory, isNewChat = false) {
    const jsonlData = chatData?.map(m => JSON.stringify(m)).join('\n');

    await queueChatSave(filePath, async () => {
        const doIntegrityCheck = (checkIntegrity && !skipIntegrityCheck);
        const chatIntegritySlug = doIntegrityCheck ? chatData?.[0]?.chat_metadata?.integrity : undefined;

        if (doIntegrityCheck) {
            const before = fs.statSync(filePath, { bigint: true, throwIfNoEntry: false });
            const valid = await checkChatIntegrity(filePath, chatIntegritySlug, before);
            if (isNewChat && before?.size) {
                const contents = await fs.promises.readFile(filePath, 'utf8');
                if (contents.split('\n').filter(line => line.trim()).length > 1) {
                    throw new IntegrityMismatchError(`Chat integrity check failed for "${filePath}". A new chat would replace an existing chat.`);
                }
            }
            // An open stream can read the old header even after the file was replaced.
            const after = fs.statSync(filePath, { bigint: true, throwIfNoEntry: false });
            if (!valid || before?.ino !== after?.ino || before?.ctimeNs !== after?.ctimeNs || before?.size !== after?.size) {
                throw new IntegrityMismatchError(`Chat integrity check failed for "${filePath}". The expected integrity slug was "${chatIntegritySlug}".`);
            }
        }

        // Save the exact on-disk bytes before a confirmed overwrite, bypassing the regular backup throttle.
        if (skipIntegrityCheck && isBackupEnabled) {
            const previousContent = await fs.promises.readFile(filePath).catch(error => {
                if (error.code === 'ENOENT') return null;
                throw error;
            });
            if (previousContent?.length) {
                await backupChat(backupDirectory, cardName, previousContent, PRE_OVERWRITE_BACKUPS_PREFIX);
            }
        }

        await tryWriteFileAsync(filePath, jsonlData);
        await getBackupFunction(handle, cardName)(backupDirectory, cardName, jsonlData);
    });
}

/**
 * Normalizes a character chat name to the on-disk JSONL filename.
 * Character metadata from older clients may already include the extension.
 * @param {string} fileName Chat name or JSONL filename
 * @returns {string} JSONL filename
 */
export function normalizeChatFileName(fileName) {
    const value = String(fileName);
    return value.toLowerCase().endsWith('.jsonl') ? value : `${value}.jsonl`;
}

router.post('/save', validateAvatarUrlMiddleware, async function (request, response) {
    try {
        const handle = request.user.profile.handle;
        const cardName = String(request.body.avatar_url).replace('.png', '');
        const chatData = request.body.chat;
        const chatFileName = normalizeChatFileName(request.body.file_name);
        const chatFilePath = path.join(request.user.directories.chats, cardName, sanitize(chatFileName));
        if (!isPathUnderParent(request.user.directories.chats, chatFilePath)) {
            return response.sendStatus(400);
        }

        if (Array.isArray(chatData)) {
            await trySaveChat(chatData, chatFilePath, request.body.force, handle, cardName, request.user.directories.backups, request.body.new_chat);
            return response.send({ ok: true });
        } else {
            return response.status(400).send({ error: 'The request\'s body.chat is not an array.' });
        }
    } catch (error) {
        if (error instanceof IntegrityMismatchError) {
            console.error(error.message);
            return response.status(400).send({ error: 'integrity' });
        }
        console.error(error);
        return response.status(500).send({ error: 'An error has occurred, see the console logs for more information.' });
    }
});

/**
 * Gets the chat as an object.
 * @param {string} chatFilePath The full chat file path.
 * @returns {Promise<object[]>} Parsed chat records. A missing or empty file returns [].
 * @throws {Error} If an existing file cannot be read or contains invalid JSON.
 */
export async function getChatData(chatFilePath) {
    const chatData = [];
    const appendRecord = line => {
        if (line.trim().length === 0) return;
        const item = tryParse(chatData.length === 0 ? line.replace(/^\uFEFF/, '') : line);
        if (!item || typeof item !== 'object' || Array.isArray(item)) {
            throw new Error(`Chat file contains invalid JSON: ${chatFilePath}`);
        }
        chatData.push(item);
    };

    // Keep only the fragments of a record that spans multiple chunks.
    const fragments = [];
    try {
        for await (const chunk of fs.createReadStream(chatFilePath, { encoding: 'utf8', highWaterMark: chatReadBlockSize })) {
            const lines = chunk.split('\n');
            const tail = lines.pop();
            if (lines.length > 0 && fragments.length > 0) {
                fragments.push(lines[0]);
                lines[0] = fragments.join('');
                fragments.length = 0;
            }
            for (const line of lines) appendRecord(line);
            if (tail) fragments.push(tail);
        }
    } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        console.warn(`File not found: ${chatFilePath}. The chat does not exist or is empty.`);
        return [];
    }
    if (fragments.length > 0) appendRecord(fragments.join(''));

    return chatData;
}

router.post('/get', validateAvatarUrlMiddleware, async function (request, response) {
    try {
        const dirName = String(request.body.avatar_url).replace('.png', '');
        const directoryPath = path.join(request.user.directories.chats, dirName);
        if (!isPathUnderParent(request.user.directories.chats, directoryPath)) {
            return response.sendStatus(400);
        }
        const chatDirExists = fs.existsSync(directoryPath);

        //if no chat dir for the character is found, make one with the character name
        if (!chatDirExists) {
            fs.mkdirSync(directoryPath);
            response.set('X-Chat-File-Exists', 'false');
            return response.send([]);
        }

        if (!request.body.file_name) {
            response.set('X-Chat-File-Exists', 'false');
            return response.send([]);
        }

        const chatFileName = normalizeChatFileName(request.body.file_name);
        const chatFilePath = path.join(directoryPath, sanitize(chatFileName));
        response.set('X-Chat-File-Exists', String(fs.existsSync(chatFilePath)));

        return response.send(await getChatData(chatFilePath));
    } catch (error) {
        console.error(error);
        return response.sendStatus(500);
    }
});

router.post('/rename', validateAvatarUrlMiddleware, async function (request, response) {
    try {
        if (!request.body || !request.body.original_file || !request.body.renamed_file) {
            return response.sendStatus(400);
        }

        const pathToFolder = request.body.is_group
            ? request.user.directories.groupChats
            : path.join(request.user.directories.chats, String(request.body.avatar_url).replace('.png', ''));
        if (!request.body.is_group && !isPathUnderParent(request.user.directories.chats, pathToFolder)) {
            return response.sendStatus(400);
        }
        const pathToOriginalFile = path.join(pathToFolder, sanitize(request.body.original_file));
        const pathToRenamedFile = path.join(pathToFolder, sanitize(request.body.renamed_file));
        const sanitizedFileName = path.parse(pathToRenamedFile).name;
        console.debug('Old chat name', pathToOriginalFile);
        console.debug('New chat name', pathToRenamedFile);

        if (!fs.existsSync(pathToOriginalFile) || fs.existsSync(pathToRenamedFile)) {
            console.error('Either Source or Destination files are not available');
            return response.status(400).send({ error: true });
        }

        fs.copyFileSync(pathToOriginalFile, pathToRenamedFile);
        fs.unlinkSync(pathToOriginalFile);
        console.info('Successfully renamed chat file.');
        return response.send({ ok: true, sanitizedFileName });
    } catch (error) {
        console.error('Error renaming chat file:', error);
        return response.status(500).send({ error: true });
    }
});

router.post('/delete', validateAvatarUrlMiddleware, async function (request, response) {
    try {
        if (!path.extname(request.body.chatfile)) {
            request.body.chatfile += '.jsonl';
        }

        const dirName = String(request.body.avatar_url).replace('.png', '');
        const chatFileName = String(request.body.chatfile);
        const chatFilePath = path.join(request.user.directories.chats, dirName, sanitize(chatFileName));
        if (!isPathUnderParent(request.user.directories.chats, chatFilePath)) {
            return response.sendStatus(400);
        }
        //Return success if the file was deleted.
        if (await tryDeleteFileAsync(chatFilePath)) {
            return response.send({ ok: true });
        } else {
            console.error('The chat file was not deleted.');
            return response.sendStatus(400);
        }
    } catch (error) {
        console.error(error);
        return response.sendStatus(500);
    }
});

router.post('/export', validateAvatarUrlMiddleware, async function (request, response) {
    if (!request.body.file || (!request.body.avatar_url && request.body.is_group === false)) {
        return response.sendStatus(400);
    }
    const pathToFolder = request.body.is_group
        ? request.user.directories.groupChats
        : path.join(request.user.directories.chats, String(request.body.avatar_url).replace('.png', ''));
    const filename = path.join(pathToFolder, sanitize(request.body.file));
    if (!request.body.is_group && !isPathUnderParent(request.user.directories.chats, filename)) {
        return response.sendStatus(400);
    }
    let exportfilename = request.body.exportfilename;
    if (!fs.existsSync(filename)) {
        const errorMessage = {
            message: `Could not find JSONL file to export. Source chat file: ${filename}.`,
        };
        console.error(errorMessage.message);
        return response.status(404).json(errorMessage);
    }
    try {
        // Short path for JSONL files
        if (request.body.format === 'jsonl') {
            try {
                const rawFile = fs.readFileSync(filename, 'utf8');
                const successMessage = {
                    message: `Chat saved to ${exportfilename}`,
                    result: rawFile,
                };

                console.info(`Chat exported as ${exportfilename}`);
                return response.status(200).json(successMessage);
            } catch (err) {
                console.error(err);
                const errorMessage = {
                    message: `Could not read JSONL file to export. Source chat file: ${filename}.`,
                };
                console.error(errorMessage.message);
                return response.status(500).json(errorMessage);
            }
        }

        const readStream = fs.createReadStream(filename);
        const rl = readline.createInterface({
            input: readStream,
        });
        let buffer = '';
        rl.on('line', (line) => {
            const data = tryParse(line);
            // Skip lines that are no messages, and non-printable/prompt-hidden messages
            if (!data || data.is_system) {
                return;
            }
            if (data.mes) {
                const name = data.name;
                const message = (data?.extra?.display_text || data?.mes || '').replace(/\r?\n/g, '\n');
                buffer += (`${name}: ${message}\n\n`);
            }
        });
        rl.on('close', () => {
            const successMessage = {
                message: `Chat saved to ${exportfilename}`,
                result: buffer,
            };
            console.info(`Chat exported as ${exportfilename}`);
            return response.status(200).json(successMessage);
        });
    } catch (err) {
        console.error('chat export failed.', err);
        return response.sendStatus(400);
    }
});

router.post('/group/import', function (request, response) {
    try {
        const filedata = request.file;

        if (!filedata) {
            return response.sendStatus(400);
        }

        const chatname = humanizedDateTime();
        const pathToUpload = path.join(filedata.destination, filedata.filename);
        const pathToNewFile = path.join(request.user.directories.groupChats, `${chatname}.jsonl`);
        const data = fs.readFileSync(pathToUpload, 'utf8');
        const importedData = removeInjectFilters(data);
        if (importedData !== data) {
            writeFileAtomicSync(pathToNewFile, importedData, 'utf8');
        } else {
            fs.copyFileSync(pathToUpload, pathToNewFile);
        }
        fs.unlinkSync(pathToUpload);
        return response.send({ res: chatname });
    } catch (error) {
        console.error(error);
        return response.send({ error: true });
    }
});

router.post('/import', validateAvatarUrlMiddleware, function (request, response) {
    if (!request.body) return response.sendStatus(400);

    const format = request.body.file_type;
    const avatarUrl = (request.body.avatar_url).replace('.png', '');
    const characterName = sanitize(request.body.character_name) || 'Character';
    const userName = sanitize(request.body.user_name) || 'User';
    const fileNames = [];

    if (!request.file) {
        return response.sendStatus(400);
    }

    const directoryPath = path.join(request.user.directories.chats, avatarUrl);
    if (!isPathUnderParent(request.user.directories.chats, directoryPath)) {
        return response.sendStatus(400);
    }

    try {
        const pathToUpload = path.join(request.file.destination, request.file.filename);
        const data = fs.readFileSync(pathToUpload, 'utf8');

        if (format === 'json') {
            fs.unlinkSync(pathToUpload);
            const jsonData = JSON.parse(data);

            /** @type {function(string, string, object): string|string[]} */
            let importFunc;

            if (jsonData.savedsettings !== undefined) { // Kobold Lite format
                importFunc = importKoboldLiteChat;
            } else if (jsonData.histories !== undefined) { // CAI Tools format
                importFunc = importCAIChat;
            } else if (Array.isArray(jsonData.data_visible)) { // oobabooga's format
                importFunc = importOobaChat;
            } else if (Array.isArray(jsonData.messages)) { // Agnai's format
                importFunc = importAgnaiChat;
            } else if (jsonData.type === 'risuChat') { // RisuAI format
                importFunc = importRisuChat;
            } else { // Unknown format
                console.error('Incorrect chat format .json');
                return response.send({ error: true });
            }

            const handleChat = (chat) => {
                const base = `${characterName} - ${humanizedDateTime()} imported`;
                const name = getUniqueName(base, candidate => fs.existsSync(path.join(directoryPath, `${candidate}.jsonl`)), { startIndex: 0 });
                if (!name) {
                    throw new Error('Could not allocate an imported chat name');
                }
                const fileName = `${name}.jsonl`;
                const filePath = path.join(directoryPath, fileName);
                fileNames.push(fileName);
                writeFileAtomicSync(filePath, chat, 'utf8');
            };

            const chat = importFunc(userName, characterName, jsonData);

            if (Array.isArray(chat)) {
                chat.forEach(handleChat);
            } else {
                handleChat(chat);
            }

            return response.send({ res: true, fileNames });
        }

        if (format === 'jsonl') {
            const importedData = removeInjectFilters(data);
            let lines = importedData.split('\n');
            const header = lines[0];

            const jsonData = JSON.parse(header);

            if (!(jsonData.user_name !== undefined || jsonData.name !== undefined || jsonData.chat_metadata !== undefined)) {
                console.error('Incorrect chat format .jsonl');
                return response.send({ error: true });
            }

            // Do a tiny bit of work to import Chub Chat data
            // Processing the entire file is so fast that it's not worth checking if it's a Chub chat first
            let flattenedChat = importedData;
            try {
                // flattening is unlikely to break, but it's not worth failing to
                // import normal chats in an attempt to import a Chub chat
                flattenedChat = flattenChubChat(userName, characterName, lines);
            } catch (error) {
                console.warn('Failed to flatten Chub Chat data: ', error);
            }

            const fileName = `${characterName} - ${humanizedDateTime()} imported.jsonl`;
            const filePath = path.join(directoryPath, fileName);
            fileNames.push(fileName);
            if (flattenedChat !== data) {
                writeFileAtomicSync(filePath, flattenedChat, 'utf8');
            } else {
                fs.copyFileSync(pathToUpload, filePath);
            }
            fs.unlinkSync(pathToUpload);
            response.send({ res: true, fileNames });
        }
    } catch (error) {
        console.error(error);
        return response.send({ error: true });
    }
});

router.post('/group/get', async (request, response, next) => {
    try {
        if (!request.body || !request.body.id) {
            return response.sendStatus(400);
        }

        const id = request.body.id;
        const chatFilePath = path.join(request.user.directories.groupChats, sanitize(`${id}.jsonl`));
        response.set('X-Chat-File-Exists', String(fs.existsSync(chatFilePath)));

        return response.send(await getChatData(chatFilePath));
    } catch (error) {
        return next(error);
    }
});

router.post('/group/info', async (request, response) => {
    try {
        if (!request.body || !request.body.id) {
            return response.sendStatus(400);
        }

        const id = request.body.id;
        const chatFilePath = path.join(request.user.directories.groupChats, sanitize(`${id}.jsonl`));

        const chatInfo = await getChatInfo(chatFilePath);
        return response.send(chatInfo);
    } catch (error) {
        console.error(error);
        return response.sendStatus(500);
    }
});

router.post('/group/delete', async (request, response) => {
    try {
        if (!request.body || !request.body.id) {
            return response.sendStatus(400);
        }

        const id = request.body.id;
        const chatFilePath = path.join(request.user.directories.groupChats, sanitize(`${id}.jsonl`));

        //Return success if the file was deleted.
        if (await tryDeleteFileAsync(chatFilePath)) {
            return response.send({ ok: true });
        } else {
            console.error('The group chat file was not deleted.');
            return response.sendStatus(400);
        }
    } catch (error) {
        console.error(error);
        return response.sendStatus(500);
    }
});

router.post('/group/save', async function (request, response) {
    try {
        if (!request.body || !request.body.id) {
            return response.sendStatus(400);
        }

        const id = request.body.id;
        const handle = request.user.profile.handle;
        const chatFilePath = path.join(request.user.directories.groupChats, sanitize(`${id}.jsonl`));
        const chatData = request.body.chat;

        if (Array.isArray(chatData)) {
            await trySaveChat(chatData, chatFilePath, request.body.force, handle, String(id), request.user.directories.backups, request.body.new_chat);
            return response.send({ ok: true });
        } else {
            return response.status(400).send({ error: 'The request\'s body.chat is not an array.' });
        }
    } catch (error) {
        if (error instanceof IntegrityMismatchError) {
            console.error(error.message);
            return response.status(400).send({ error: 'integrity' });
        }
        console.error(error);
        return response.status(500).send({ error: 'An error has occurred, see the console logs for more information.' });
    }
});

router.post('/search', validateAvatarUrlMiddleware, async function (request, response) {
    try {
        const { query, avatar_url, group_id } = request.body;

        /** @type {string[]} */
        let chatFiles = [];

        if (group_id) {
            // Find group's chat IDs first
            const groupDir = path.join(request.user.directories.groups);
            const groupFiles = fs.readdirSync(groupDir)
                .filter(file => path.extname(file) === '.json');

            let targetGroup;
            for (const groupFile of groupFiles) {
                try {
                    const groupData = JSON.parse(fs.readFileSync(path.join(groupDir, groupFile), 'utf8'));
                    if (groupData.id === group_id) {
                        targetGroup = groupData;
                        break;
                    }
                } catch (error) {
                    console.warn(groupFile, 'group file is corrupted:', error);
                }
            }

            if (!Array.isArray(targetGroup?.chats)) {
                return response.send([]);
            }

            // Find group chat files for given group ID
            const groupChatsDir = path.join(request.user.directories.groupChats);
            chatFiles = targetGroup.chats
                .map(chatId => path.join(groupChatsDir, sanitize(`${chatId}.jsonl`)))
                .filter(fileName => fs.existsSync(fileName));
        } else {
            // Regular character chat directory
            const character_name = sanitizeFileName(String(avatar_url ?? '').replace('.png', ''));
            const directoryPath = path.join(request.user.directories.chats, character_name);

            if (!character_name || !fs.existsSync(directoryPath)) {
                return response.send([]);
            }

            chatFiles = fs.readdirSync(directoryPath)
                .filter(file => path.extname(file) === '.jsonl')
                .map(fileName => path.join(directoryPath, fileName));
        }

        /**
         * @type {SearchChatResult[]}
         * @typedef {object} SearchChatResult
         * @property {string} [file_name] - The name of the chat file
         * @property {string} [file_size] - The size of the chat file in a human-readable format
         * @property {number} [message_count] - The number of messages in the chat
         * @property {number|string} [last_mes] - The timestamp of the last message
         * @property {string} [preview_message] - A preview of the last message
         */
        const results = [];

        /** @type {string[]} */
        const fragments = query ? query.trim().toLowerCase().split(/\s+/).filter(x => x) : [];

        /** @type {ChatMatchFunction} */
        const createTextMatcher = () => {
            const unmatchedFragments = new Set(fragments);
            return (text) => {
                const normalizedText = String(text ?? '').toLowerCase();
                for (const fragment of unmatchedFragments) {
                    if (normalizedText.includes(fragment)) {
                        unmatchedFragments.delete(fragment);
                    }
                }
                return unmatchedFragments.size === 0;
            };
        };

        const hasTextMatch = (textArray) => {
            if (fragments.length === 0) {
                return true;
            }
            return fragments.every(fragment => textArray.some(text => String(text ?? '').toLowerCase().includes(fragment)));
        };

        const chatInfos = await mapWithConcurrency(chatFiles, (chatFile) => {
            const matcher = query ? createTextMatcher() : null;
            return getChatInfo(chatFile, {}, false, matcher);
        }, chatScanConcurrency);

        for (const chatInfo of chatInfos) {
            const hasMatch = chatInfo.match || hasTextMatch([chatInfo.file_id ?? '']);

            // Skip corrupted or invalid chat files
            if (!chatInfo.file_name) {
                continue;
            }

            // Empty chats without a file name match are skipped when searching with a query
            if (query && chatInfo.chat_items === 0 && !hasMatch) {
                continue;
            }

            // If no search query or a match was found, include the chat in results
            if (!query || hasMatch) {
                results.push({
                    file_name: chatInfo.file_id,
                    file_size: chatInfo.file_size,
                    message_count: chatInfo.chat_items,
                    last_mes: chatInfo.last_mes,
                    preview_message: getPreviewMessage(chatInfo.mes),
                });
            }
        }

        return response.send(results);
    } catch (error) {
        console.error('Chat search error:', error);
        return response.status(500).json({ error: 'Search failed' });
    }
});

router.post('/recent', async function (request, response) {
    try {
        /** @typedef {{pngFile?: string, groupId?: string, filePath: string, mtime: number}} ChatFile */
        /** @type {ChatFile[]} */
        const allChatFiles = [];
        /** @type {import('../../public/scripts/welcome-screen.js').PinnedChat[]} */
        const pinnedChats = Array.isArray(request.body.pinned) ? request.body.pinned : [];

        const getCharacterChatFiles = async () => {
            const pngDirents = await fs.promises.readdir(request.user.directories.characters, { withFileTypes: true });
            const pngFiles = pngDirents.filter(e => e.isFile() && path.extname(e.name) === '.png').map(e => e.name);

            const chatFilesByCharacter = await mapWithConcurrency(pngFiles, async (pngFile) => {
                const chatsDirectory = pngFile.replace('.png', '');
                const pathToChats = path.join(request.user.directories.chats, chatsDirectory);
                let chatFiles;
                try {
                    chatFiles = await fs.promises.readdir(pathToChats, { withFileTypes: true });
                } catch (error) {
                    if (error.code === 'ENOENT' || error.code === 'ENOTDIR') {
                        return [];
                    }
                    throw error;
                }

                const jsonlFiles = chatFiles.filter(file => file.isFile() && path.extname(file.name) === '.jsonl');
                const entries = await mapWithConcurrency(jsonlFiles, async (file) => {
                    const filePath = path.join(pathToChats, file.name);
                    try {
                        const stats = await fs.promises.stat(filePath);
                        return { pngFile, filePath, mtime: stats.mtimeMs };
                    } catch (error) {
                        if (error.code === 'ENOENT') {
                            return null;
                        }
                        throw error;
                    }
                }, chatScanConcurrency);

                return entries.filter(Boolean);
            }, chatScanConcurrency);

            allChatFiles.push(...chatFilesByCharacter.flat());
        };

        const getGroupChatFiles = async () => {
            const groupDirents = await fs.promises.readdir(request.user.directories.groups, { withFileTypes: true });
            const groups = groupDirents.filter(e => e.isFile() && path.extname(e.name) === '.json').map(e => e.name);

            const groupChatFiles = await mapWithConcurrency(groups, async (group) => {
                try {
                    const groupPath = path.join(request.user.directories.groups, group);
                    const groupContents = await fs.promises.readFile(groupPath, 'utf8');
                    const groupData = JSON.parse(groupContents);

                    if (!Array.isArray(groupData.chats)) {
                        return [];
                    }

                    const entries = await mapWithConcurrency(groupData.chats, async (chat) => {
                        const filePath = path.join(request.user.directories.groupChats, sanitize(`${chat}.jsonl`));
                        try {
                            const stats = await fs.promises.stat(filePath);
                            return { groupId: groupData.id, filePath, mtime: stats.mtimeMs };
                        } catch (error) {
                            if (error.code === 'ENOENT') {
                                return null;
                            }
                            throw error;
                        }
                    }, chatScanConcurrency);

                    return entries.filter(Boolean);
                } catch (error) {
                    // Skip group files that can't be read or parsed
                    return [];
                }
            }, chatScanConcurrency);

            allChatFiles.push(...groupChatFiles.flat());
        };

        const getRootChatFiles = async () => {
            const dirents = await fs.promises.readdir(request.user.directories.chats, { withFileTypes: true });
            const chatFiles = dirents.filter(e => e.isFile() && path.extname(e.name) === '.jsonl');

            const entries = await mapWithConcurrency(chatFiles, async (file) => {
                const filePath = path.join(request.user.directories.chats, file.name);
                try {
                    const stats = await fs.promises.stat(filePath);
                    return { filePath, mtime: stats.mtimeMs };
                } catch (error) {
                    if (error.code === 'ENOENT') {
                        return null;
                    }
                    throw error;
                }
            }, chatScanConcurrency);

            allChatFiles.push(...entries.filter(Boolean));
        };

        await Promise.allSettled([getCharacterChatFiles(), getGroupChatFiles(), getRootChatFiles()]);

        const max = parseInt(request.body.max ?? Number.MAX_SAFE_INTEGER) + pinnedChats.length;
        const isPinned = (/** @type {ChatFile} */ chatFile) => pinnedChats.some(p => p.file_name === path.basename(chatFile.filePath) && (p.avatar === chatFile.pngFile || p.group === chatFile.groupId));
        const recentChats = allChatFiles.sort((a, b) => {
            const isAPinned = isPinned(a);
            const isBPinned = isPinned(b);

            if (isAPinned && !isBPinned) return -1;
            if (!isAPinned && isBPinned) return 1;

            return b.mtime - a.mtime;
        }).slice(0, max);
        const withMetadata = !!request.body.metadata;
        const chatData = await mapWithConcurrency(recentChats, async file => {
            const additionalData = file.groupId ? { group: file.groupId } : { avatar: file.pngFile };
            try {
                return await getChatInfo(file.filePath, additionalData, withMetadata);
            } catch {
                return null;
            }
        }, chatScanConcurrency);
        const validFiles = chatData.filter(i => i?.file_name);

        return response.send(validFiles);
    } catch (error) {
        console.error(error);
        return response.sendStatus(500);
    }
});

import fs, { promises as fsPromises } from 'node:fs';
import path from 'node:path';

import express from 'express';
import _ from 'lodash';
import { sync as writeFileAtomicSync } from 'write-file-atomic';
import bytes from 'bytes';

import { SETTINGS_FILE } from '../constants.js';
import { getConfigValue, generateTimestamp, mapWithConcurrency, removeOldBackups } from '../util.js';
import { getAllUserHandles, getUserDirectories } from '../users.js';
import { getFileNameValidationFunction } from '../middleware/validateFileName.js';
import { router as catalogRouter, lazyPresetsEnabled, lazyQuickRepliesEnabled } from './settings-catalog.js';

const ENABLE_EXTENSIONS = !!getConfigValue('extensions.enabled', true, 'boolean');
const ENABLE_EXTENSIONS_AUTO_UPDATE = !!getConfigValue('extensions.autoUpdate', true, 'boolean');
const ENABLE_ACCOUNTS = !!getConfigValue('enableUserAccounts', false, 'boolean');
const ENABLE_REQUEST_COMPRESSION = !!getConfigValue('performance.requestCompression.enabled', false, 'boolean');
const ENABLE_CHARACTER_BOOTSTRAP = !!getConfigValue('performance.characterCatalogStartup', false, 'boolean')
    && !!getConfigValue('performance.lazyLoadCharacters', false, 'boolean');
const REQUEST_COMPRESSION_MIN = bytes.parse(getConfigValue('performance.requestCompression.minPayloadSize', '256kb'));
const REQUEST_COMPRESSION_MAX = bytes.parse(getConfigValue('performance.requestCompression.maxPayloadSize', '8mb'));
const REQUEST_COMPRESSION_TIMEOUT = Number(getConfigValue('performance.requestCompression.timeout', 3000, 'number'));
const settingsCollectionConcurrency = 2;

// 10 minutes
const AUTOSAVE_INTERVAL = 10 * 60 * 1000;

/**
 * Map of functions to trigger settings autosave for a user.
 * @type {Map<string, function>}
 */
const AUTOSAVE_FUNCTIONS = new Map();

/**
 * Triggers autosave for a user every 10 minutes.
 * @param {string} handle User handle
 * @returns {void}
 */
function triggerAutoSave(handle) {
    if (!AUTOSAVE_FUNCTIONS.has(handle)) {
        const throttledAutoSave = _.throttle(() => backupUserSettings(handle, true), AUTOSAVE_INTERVAL);
        AUTOSAVE_FUNCTIONS.set(handle, throttledAutoSave);
    }

    const functionToCall = AUTOSAVE_FUNCTIONS.get(handle);
    if (functionToCall && typeof functionToCall === 'function') {
        functionToCall();
    }
}

/**
 * Reads and parses files from a directory.
 * @param {string} directoryPath Path to the directory
 * @param {string} fileExtension File extension
 * @returns {Promise<Array>} Parsed files
 */
export async function readAndParseFromDirectory(directoryPath, fileExtension = '.json') {
    const files = (await fsPromises.readdir(directoryPath))
        .filter(x => path.parse(x).ext == fileExtension)
        .sort();

    const parsedFiles = await mapWithConcurrency(files, async item => {
        try {
            const file = await fsPromises.readFile(path.join(directoryPath, item), 'utf-8');
            return fileExtension == '.json' ? JSON.parse(file) : file;
        } catch {
            // skip
            return undefined;
        }
    }, settingsCollectionConcurrency);

    return parsedFiles.filter(item => item !== undefined);
}

/**
 * Gets a sort function for sorting strings.
 * @param {*} _
 * @returns {(a: string, b: string) => number} Sort function
 */
function sortByName(_) {
    return (a, b) => a.localeCompare(b);
}

/**
 * Gets backup file prefix for user settings.
 * @param {string} handle User handle
 * @returns {string} File prefix
 */
export function getSettingsBackupFilePrefix(handle) {
    return `settings_${handle}_`;
}

async function readPresetsFromDirectory(directoryPath, options = {}) {
    const {
        sortFunction,
        removeFileExtension = false,
        fileExtension = '.json',
    } = options;

    const files = (await fsPromises.readdir(directoryPath)).sort(sortFunction).filter(x => path.parse(x).ext == fileExtension);
    const presets = await mapWithConcurrency(files, async item => {
        try {
            const file = await fsPromises.readFile(path.join(directoryPath, item), 'utf8');
            JSON.parse(file);
            return {
                file,
                name: removeFileExtension ? item.replace(/\.[^/.]+$/, '') : item,
            };
        } catch {
            // skip
            console.warn(`${item} is not a valid JSON`);
            return undefined;
        }
    }, settingsCollectionConcurrency);

    const validPresets = presets.filter(item => item !== undefined);

    return {
        fileContents: validPresets.map(item => item.file),
        fileNames: validPresets.map(item => item.name),
    };
}

async function backupSettings() {
    try {
        const userHandles = await getAllUserHandles();

        for (const handle of userHandles) {
            backupUserSettings(handle, true);
        }
    } catch (err) {
        console.error('Could not backup settings file', err);
    }
}

/**
 * Makes a backup of the user's settings file.
 * @param {string} handle User handle
 * @param {boolean} preventDuplicates Prevent duplicate backups
 * @returns {void}
 */
function backupUserSettings(handle, preventDuplicates) {
    const userDirectories = getUserDirectories(handle);

    if (!fs.existsSync(userDirectories.root)) {
        return;
    }

    const backupFile = path.join(userDirectories.backups, `${getSettingsBackupFilePrefix(handle)}${generateTimestamp()}.json`);
    const sourceFile = path.join(userDirectories.root, SETTINGS_FILE);

    if (preventDuplicates && isDuplicateBackup(handle, sourceFile)) {
        return;
    }

    if (!fs.existsSync(sourceFile)) {
        return;
    }

    fs.copyFileSync(sourceFile, backupFile);
    removeOldBackups(userDirectories.backups, `settings_${handle}`);
}

/**
 * Checks if the backup would be a duplicate.
 * @param {string} handle User handle
 * @param {string} sourceFile Source file path
 * @returns {boolean} True if the backup is a duplicate
 */
function isDuplicateBackup(handle, sourceFile) {
    const latestBackup = getLatestBackup(handle);
    if (!latestBackup) {
        return false;
    }
    return areFilesEqual(latestBackup, sourceFile);
}

/**
 * Returns true if the two files are equal.
 * @param {string} file1 File path
 * @param {string} file2 File path
 */
function areFilesEqual(file1, file2) {
    let stat1, stat2;
    try {
        stat1 = fs.statSync(file1);
        stat2 = fs.statSync(file2);
    } catch {
        return false;
    }

    // A cheap size check avoids reading both (potentially ~1.2MB) files when they differ.
    if (stat1.size !== stat2.size) {
        return false;
    }

    const content1 = fs.readFileSync(file1);
    const content2 = fs.readFileSync(file2);
    return content1.equals(content2);
}

/**
 * Gets the latest backup file for a user.
 * @param {string} handle User handle
 * @returns {string|null} Latest backup file. Null if no backup exists.
 */
function getLatestBackup(handle) {
    const userDirectories = getUserDirectories(handle);
    const prefix = getSettingsBackupFilePrefix(handle);
    // Backup filenames embed a sortable timestamp: `${prefix}YYYYMMDD-HHmmss.json`.
    // Picking the lexicographically greatest name avoids a statSync per backup file.
    let latestBackup = null;
    for (const name of fs.readdirSync(userDirectories.backups)) {
        if (name.startsWith(prefix) && (latestBackup === null || name > latestBackup)) {
            latestBackup = name;
        }
    }
    if (!latestBackup) {
        return null;
    }
    return path.join(userDirectories.backups, latestBackup);
}

export const router = express.Router();
router.use('/catalog', catalogRouter);

router.post('/save', function (request, response) {
    try {
        const pathToSettings = path.join(request.user.directories.root, SETTINGS_FILE);
        writeFileAtomicSync(pathToSettings, JSON.stringify(request.body, null, 4), 'utf8');
        triggerAutoSave(request.user.profile.handle);
        response.send({ result: 'ok' });
    } catch (err) {
        console.error(err);
        response.send(err);
    }
});

// Wintermute's code
router.post('/get', async (request, response) => {
    const directories = request.user.directories;
    const lazyPresets = lazyPresetsEnabled && request.body?.supportsLazyPresets === true;
    const lazyQuickReplies = ENABLE_EXTENSIONS && lazyQuickRepliesEnabled && request.body?.supportsLazyQuickReplies === true;

    try {
        const [
            settings,
            { fileContents: novelai_settings, fileNames: novelai_setting_names },
            { fileContents: openai_settings, fileNames: openai_setting_names },
            { fileContents: textgenerationwebui_presets, fileNames: textgenerationwebui_preset_names },
            { fileContents: koboldai_settings, fileNames: koboldai_setting_names },
            worldFiles,
            themes,
            movingUIPresets,
            quickReplyPresets,
            instruct,
            context,
            sysprompt,
            reasoning,
        ] = await Promise.all([
            fsPromises.readFile(path.join(directories.root, SETTINGS_FILE), 'utf8'),
            lazyPresets ? {} : readPresetsFromDirectory(directories.novelAI_Settings, {
                sortFunction: sortByName(directories.novelAI_Settings),
                removeFileExtension: true,
            }),
            lazyPresets ? {} : readPresetsFromDirectory(directories.openAI_Settings, {
                sortFunction: sortByName(directories.openAI_Settings),
                removeFileExtension: true,
            }),
            lazyPresets ? {} : readPresetsFromDirectory(directories.textGen_Settings, {
                sortFunction: sortByName(directories.textGen_Settings),
                removeFileExtension: true,
            }),
            lazyPresets ? {} : readPresetsFromDirectory(directories.koboldAI_Settings, {
                sortFunction: sortByName(directories.koboldAI_Settings),
                removeFileExtension: true,
            }),
            fsPromises.readdir(directories.worlds),
            readAndParseFromDirectory(directories.themes),
            readAndParseFromDirectory(directories.movingUI),
            lazyQuickReplies ? undefined : readAndParseFromDirectory(directories.quickreplies),
            lazyPresets ? undefined : readAndParseFromDirectory(directories.instruct),
            lazyPresets ? undefined : readAndParseFromDirectory(directories.context),
            lazyPresets ? undefined : readAndParseFromDirectory(directories.sysprompt),
            lazyPresets ? undefined : readAndParseFromDirectory(directories.reasoning),
        ]);

        const world_names = worldFiles
            .filter(file => path.extname(file).toLowerCase() === '.json')
            .sort((a, b) => a.localeCompare(b))
            .map(item => path.parse(item).name);

        return response.send({
            settings,
            ...(lazyPresets ? { lazyPresets } : {}),
            ...(lazyQuickReplies ? { lazyQuickReplies } : {}),
            ...(ENABLE_CHARACTER_BOOTSTRAP ? { characterCatalogStartup: true } : {}),
            koboldai_settings,
            koboldai_setting_names,
            world_names,
            novelai_settings,
            novelai_setting_names,
            openai_settings,
            openai_setting_names,
            textgenerationwebui_presets,
            textgenerationwebui_preset_names,
            themes,
            movingUIPresets,
            quickReplyPresets,
            instruct,
            context,
            sysprompt,
            reasoning,
            enable_extensions: ENABLE_EXTENSIONS,
            enable_extensions_auto_update: ENABLE_EXTENSIONS_AUTO_UPDATE,
            enable_accounts: ENABLE_ACCOUNTS,
            request_compression: {
                enabled: ENABLE_REQUEST_COMPRESSION,
                minPayloadSize: REQUEST_COMPRESSION_MIN || 0,
                maxPayloadSize: REQUEST_COMPRESSION_MAX || 0,
                timeout: REQUEST_COMPRESSION_TIMEOUT || 0,
            },
        });
    } catch (error) {
        return response.sendStatus(500);
    }
});

router.post('/get-snapshots', async (request, response) => {
    try {
        const snapshots = fs.readdirSync(request.user.directories.backups);
        const userFilesPattern = getSettingsBackupFilePrefix(request.user.profile.handle);
        const userSnapshots = snapshots.filter(x => x.startsWith(userFilesPattern));

        const result = userSnapshots.map(x => {
            const stat = fs.statSync(path.join(request.user.directories.backups, x));
            return { date: stat.ctimeMs, name: x, size: stat.size };
        });

        response.json(result);
    } catch (error) {
        console.error(error);
        response.sendStatus(500);
    }
});

router.post('/load-snapshot', getFileNameValidationFunction('name'), async (request, response) => {
    try {
        const userFilesPattern = getSettingsBackupFilePrefix(request.user.profile.handle);

        if (!request.body.name || !request.body.name.startsWith(userFilesPattern)) {
            return response.status(400).send({ error: 'Invalid snapshot name' });
        }

        const snapshotName = request.body.name;
        const snapshotPath = path.join(request.user.directories.backups, snapshotName);

        if (!fs.existsSync(snapshotPath)) {
            return response.sendStatus(404);
        }

        const content = fs.readFileSync(snapshotPath, 'utf8');

        response.send(content);
    } catch (error) {
        console.error(error);
        response.sendStatus(500);
    }
});

router.post('/make-snapshot', async (request, response) => {
    try {
        backupUserSettings(request.user.profile.handle, false);
        response.sendStatus(204);
    } catch (error) {
        console.error(error);
        response.sendStatus(500);
    }
});

router.post('/restore-snapshot', getFileNameValidationFunction('name'), async (request, response) => {
    try {
        const userFilesPattern = getSettingsBackupFilePrefix(request.user.profile.handle);

        if (!request.body.name || !request.body.name.startsWith(userFilesPattern)) {
            return response.status(400).send({ error: 'Invalid snapshot name' });
        }

        const snapshotName = request.body.name;
        const snapshotPath = path.join(request.user.directories.backups, snapshotName);

        if (!fs.existsSync(snapshotPath)) {
            return response.sendStatus(404);
        }

        const content = fs.readFileSync(snapshotPath, 'utf8').replace(/^\uFEFF/, '');
        let settings;
        try {
            settings = JSON.parse(content);
        } catch {
            settings = null;
        }
        if (!settings || typeof settings !== 'object' || Array.isArray(settings)) {
            return response.status(400).send({ error: 'The snapshot is not a valid settings file.' });
        }

        const pathToSettings = path.join(request.user.directories.root, SETTINGS_FILE);
        writeFileAtomicSync(pathToSettings, content, 'utf8');

        response.sendStatus(204);
    } catch (error) {
        console.error(error);
        response.sendStatus(500);
    }
});

/**
 * Initializes the settings endpoint
 */
export async function init() {
    await backupSettings();
}

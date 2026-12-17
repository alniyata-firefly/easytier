import { type as osType } from '@tauri-apps/plugin-os'
import * as Network from '../../../easytier-web/frontend-lib/src/types/network'
import * as backend from './backend'
import { buildConfigServerUrl, splitConfigServerUrl } from './config_server_credentials'
import type { ConfigSource, Mode } from './types'

interface AndroidPrefsCache {
  profile: Mode
  selected_network: string | null
}

let androidPrefs: AndroidPrefsCache | undefined
let androidConfigs: StoredGuiConfig[] | undefined
let androidPrefsWrite: Promise<void> = Promise.resolve()

export async function bootstrapAndroidManagement(): Promise<Mode> {
  let snapshot = await backend.bootstrapAndroidManagementStorage(null)
  if (!snapshot) {
    const raw = localStorage.getItem('networkList')
    const entries: unknown = JSON.parse(raw || '[]')
    if (
      !Array.isArray(entries) ||
      entries.some(entry => !entry || typeof entry !== 'object' || ('config' in entry && !entry.config))
    ) {
      throw new Error('Invalid legacy network storage; migration was not performed')
    }
    const configs = parseStoredConfigs(raw)
    const legacyProfile = loadMode('android')
    snapshot = await backend.bootstrapAndroidManagementStorage({
      schema_version: 1,
      configs: configs.map(({ config, source }) => ({
        config: Network.toBackendNetworkConfig(config),
        source,
      })),
      desired_enabled: [],
      profile: legacyProfile as unknown as Record<string, unknown>,
      selected_network: localStorage.getItem('last_network_instance_id'),
    })
  }
  if (!snapshot) throw new Error('Android management storage was not initialized')
  const mode = normalizeLoadedMode(snapshot.profile, 'android')
  androidPrefs = { profile: mode, selected_network: snapshot.selected_network ?? null }
  androidConfigs = parseStoredConfigs(JSON.stringify(snapshot.configs))
  localStorage.removeItem('networkList')
  localStorage.removeItem('app_mode')
  localStorage.removeItem('last_network_instance_id')
  return mode
}

function persistAndroidConfigs(configs: StoredGuiConfig[]): void {
  androidConfigs = configs
  const payload = configs.map(({ config, source }) => ({
    config: Network.toBackendNetworkConfig(config),
    source,
  }))
  androidPrefsWrite = androidPrefsWrite
    .catch(() => undefined)
    .then(() => backend.saveAndroidManagementConfigs(payload))
}

function persistAndroidPrefs(change: Partial<AndroidPrefsCache>): void {
  if (!androidPrefs) return
  const next = { ...androidPrefs, ...change }
  androidPrefs = next
  androidPrefsWrite = androidPrefsWrite
    .catch(() => undefined)
    .then(() =>
      backend.saveAndroidManagementPreferences(next.profile as unknown as Record<string, unknown>, next.selected_network),
    )
}

export interface StoredGuiConfig {
  config: Network.NetworkConfig
  source: ConfigSource
}

const uuidPattern = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i

export function normalizeConfigSource(source: unknown): ConfigSource {
  return source === 'web' || source === 'webhook' ? 'web' : source === 'user' ? 'user' : 'legacy'
}

export function parseStoredConfigs(raw: string | null): StoredGuiConfig[] {
  let parsed: unknown
  try {
    parsed = JSON.parse(raw || '[]')
  } catch {
    return []
  }
  if (!Array.isArray(parsed)) return []
  const configs = new Map<string, StoredGuiConfig>()
  for (const entry of parsed) {
    if (!entry || typeof entry !== 'object') continue
    const value = 'config' in entry ? entry.config : entry
    if (!value || typeof value !== 'object' || typeof value.instance_id !== 'string' || !uuidPattern.test(value.instance_id)) {
      continue
    }
    try {
      const config = Network.normalizeNetworkConfig(value)
      const source = normalizeConfigSource(entry.source)
      const previous = configs.get(config.instance_id)
      configs.set(config.instance_id, { config, source: previous?.source === 'web' ? 'web' : source })
    } catch {
      // 单条配置解析失败时保留其余存储项完整，不清空整体缓存。
    }
  }
  return [...configs.values()]
}

export function loadStoredConfigs(): StoredGuiConfig[] {
  if (androidConfigs !== undefined) return [...androidConfigs]
  return parseStoredConfigs(localStorage.getItem('networkList'))
}

export function saveStoredConfigs(configs: unknown): void {
  const normalized = parseStoredConfigs(JSON.stringify(configs))
  if (androidConfigs !== undefined) {
    // Android 端配置权威存储位于原生加密快照，前端仅同步内存缓存，不回写明文 localStorage。
    androidConfigs = normalized
    return
  }
  localStorage.setItem('networkList', JSON.stringify(normalized))
}

function editableRawConfigs(id: string): unknown[] {
  const raw = localStorage.getItem('networkList')
  let entries: unknown
  try {
    entries = JSON.parse(raw || '[]')
  } catch {
    throw new Error('local_config_storage_invalid')
  }
  if (!Array.isArray(entries)) throw new Error('local_config_storage_invalid')
  return entries.filter(entry => {
    if (!entry || typeof entry !== 'object') return true
    const config = 'config' in entry ? entry.config : entry
    if (!config || typeof config !== 'object' || !('instance_id' in config) || config.instance_id !== id) return true
    if ('source' in entry && normalizeConfigSource(entry.source) === 'web') throw new Error('managed_config_read_only')
    return false
  })
}

export function saveLocalStoredConfig(config: Network.NetworkConfig): void {
  if (androidConfigs !== undefined) {
    const existing = androidConfigs.find(entry => entry.config.instance_id === config.instance_id)
    if (existing?.source === 'web') throw new Error('managed_config_read_only')
    const [normalized] = parseStoredConfigs(JSON.stringify([{ config, source: existing?.source ?? 'user' }]))
    if (!normalized) throw new Error('local_config_invalid')
    const remaining = androidConfigs.filter(entry => entry.config.instance_id !== config.instance_id)
    persistAndroidConfigs([...remaining, normalized])
    return
  }
  const entries = editableRawConfigs(config.instance_id)
  const source = loadStoredConfigs().find(entry => entry.config.instance_id === config.instance_id)?.source ?? 'user'
  const [normalized] = parseStoredConfigs(JSON.stringify([{ config, source }]))
  if (!normalized) throw new Error('local_config_invalid')
  localStorage.setItem('networkList', JSON.stringify([...entries, normalized]))
}

export function removeLocalStoredConfig(id: string): void {
  if (androidConfigs !== undefined) {
    const existing = androidConfigs.find(entry => entry.config.instance_id === id)
    if (existing?.source === 'web') throw new Error('managed_config_read_only')
    persistAndroidConfigs(androidConfigs.filter(entry => entry.config.instance_id !== id))
    return
  }
  localStorage.setItem('networkList', JSON.stringify(editableRawConfigs(id)))
}

export function loadEnabledNetworks(): string[] {
  try {
    const ids: unknown = JSON.parse(localStorage.getItem('enabled_networks') || '[]')
    return Array.isArray(ids) ? ids.filter((id): id is string => typeof id === 'string' && uuidPattern.test(id)) : []
  } catch {
    return []
  }
}

export function saveEnabledNetworks(ids: unknown): void {
  if (!Array.isArray(ids)) return
  localStorage.setItem(
    'enabled_networks',
    JSON.stringify([...new Set(ids.filter(id => typeof id === 'string' && uuidPattern.test(id)))]),
  )
}

export function loadLastNetworkInstanceId(): string | null {
  return androidPrefs ? androidPrefs.selected_network : localStorage.getItem('last_network_instance_id')
}

export function saveLastNetworkInstanceId(id: string): void {
  if (androidPrefs) {
    persistAndroidPrefs({ selected_network: id })
    return
  }
  localStorage.setItem('last_network_instance_id', id)
}

export function saveMode(mode: Mode): void {
  if (androidPrefs) {
    persistAndroidPrefs({ profile: { ...mode, mode: 'normal' } })
    return
  }
  localStorage.setItem('app_mode', JSON.stringify(mode))
}

export function loadLocalClientPaused(): boolean {
  return localStorage.getItem('local_client_paused') === 'true'
}

export function saveLocalClientPaused(paused: boolean): void {
  localStorage.setItem('local_client_paused', String(paused))
}

function normalizeLoadedMode(value: unknown, platform: string): Mode {
  const mode: Mode =
    value &&
    typeof value === 'object' &&
    'mode' in value &&
    ['normal', 'service', 'remote'].includes(String((value as { mode?: unknown }).mode))
      ? { ...(value as Mode) }
      : { mode: 'normal' }

  if (mode.config_server_url && typeof mode.config_server_url !== 'string') {
    mode.config_server_url = undefined
    mode.config_server_needs_credentials = true
  }
  if (mode.config_server_url) {
    const credentials = splitConfigServerUrl(mode.config_server_url)
    if (credentials.legacy) {
      mode.config_server_url = undefined
      mode.config_server_needs_credentials = true
    } else {
      try {
        mode.config_server_url = buildConfigServerUrl(credentials.address, credentials.token)
      } catch {
        mode.config_server_url = undefined
        mode.config_server_needs_credentials = true
      }
    }
  }
  if (typeof mode.config_server_public_key === 'string') {
    const trimmed = mode.config_server_public_key.trim()
    if (trimmed) mode.config_server_public_key = trimmed
    else delete mode.config_server_public_key
  } else {
    delete mode.config_server_public_key
  }
  return platform === 'android' ? { ...mode, mode: 'normal' } : mode
}

export function loadMode(platform = osType()): Mode {
  if (platform === 'android' && androidPrefs) return { ...androidPrefs.profile }
  let parsed: unknown = {}
  try {
    parsed = JSON.parse(localStorage.getItem('app_mode') || '{}')
  } catch {
    parsed = {}
  }
  return normalizeLoadedMode(parsed, platform)
}

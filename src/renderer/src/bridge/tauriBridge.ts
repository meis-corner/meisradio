import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import type { MeisRadioApi } from '../types/api'

export function isTauriEnv(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
}

function createEventListener<T>(eventName: string) {
  return (callback: (payload: T) => void): (() => void) => {
    let unlistenFn: (() => void) | null = null
    let cancelled = false

    listen<T>(eventName, (event) => {
      if (!cancelled) {
        callback(event.payload)
      }
    })
      .then((unlisten) => {
        if (cancelled) {
          unlisten()
        } else {
          unlistenFn = unlisten
        }
      })
      .catch(() => {})

    return () => {
      cancelled = true
      if (unlistenFn) {
        unlistenFn()
        unlistenFn = null
      }
    }
  }
}

export const tauriApi: MeisRadioApi = {
  getConfig: () => invoke('music_get_config'),
  saveConfig: (data) => invoke('music_save_config', { data }),
  registerDroppedFiles: (paths) => invoke('music_register_dropped_files', { paths }),

  updateTags: (filePath, tags, imagePath) =>
    invoke('music_update_tags', { filePath, tags, imagePath }),
  getTrackDetails: (filePath) => invoke('music_get_track_details', { filePath }),
  selectImageFile: () => invoke('music_select_image_file'),

  downloadCloudFile: (url, filename, existingTracks) =>
    invoke('music_download_cloud_file', { url, filename, existingTracks }),
  downloadMultipleFiles: (files, existingTracks) =>
    invoke('music_download_multiple_files', { files, existingTracks }),
  fetchDriveFiles: (folderId) => invoke('music_fetch_drive_files', { folderId }),
  setLibraryFolder: () => invoke('music_set_library_folder'),
  addLibraryFolder: () => invoke('music_add_library_folder'),
  removeLibraryFolder: (folderPath) => invoke('music_remove_library_folder', { folderPath }),
  updateLibraryFolder: (oldPath) => invoke('music_update_library_folder', { oldPath }),
  getLibrary: (forceRefresh, hardRescan) =>
    invoke('music_get_library', { forceRefresh, hardRescan }),
  renamePlaylist: (oldName, newName) => invoke('music_rename_playlist', { oldName, newName }),
  setPlaylistThumbnail: (playlistName) => invoke('music_set_playlist_thumbnail', { playlistName }),
  autoGeneratePlaylists: () => invoke('music_auto_generate_playlists'),

  getUserPlaylists: () => invoke('music_get_user_playlists'),
  createUserPlaylist: (name, description, thumbnail) =>
    invoke('music_create_user_playlist', { name, description, thumbnail }),
  deleteUserPlaylist: (playlistId) => invoke('music_delete_user_playlist', { playlistId }),
  renameUserPlaylist: (playlistId, newName) =>
    invoke('music_rename_user_playlist', { playlistId, newName }),
  updateUserPlaylist: (playlistId, updates) =>
    invoke('music_update_user_playlist', { playlistId, updates }),
  pickImage: () => invoke('music_pick_image'),
  setUserPlaylistThumbnail: (playlistId, customPath) =>
    invoke('music_set_user_playlist_thumbnail', { playlistId, customPath }),
  addTracksToUserPlaylist: (playlistId, trackPaths) =>
    invoke('music_add_tracks_to_user_playlist', { playlistId, trackPaths }),
  removeTrackFromUserPlaylist: (playlistId, trackPath) =>
    invoke('music_remove_track_from_user_playlist', { playlistId, trackPath }),
  reorderUserPlaylistTracks: (playlistId, trackIds) =>
    invoke('music_reorder_user_playlist_tracks', { playlistId, trackIds }),
  readLrcFile: (filePath) => invoke('music_read_lyrics', { filePath }),
  readAudioBuffer: async (filePath, startTime, endTime) => {
    const raw = await invoke<ArrayBuffer>('music_read_audio_buffer', {
      filePath,
      startTime,
      endTime
    })
    if (!(raw instanceof ArrayBuffer) || raw.byteLength < 24) {
      return { success: false, error: 'Invalid audio buffer response' }
    }
    const view = new DataView(raw)
    const ok = view.getUint32(0, true) === 1
    if (!ok) {
      const msgBytes = new Uint8Array(raw, 24)
      const msg = new TextDecoder().decode(msgBytes)
      return { success: false, error: msg || 'Read failed' }
    }
    const segmented = view.getUint32(4, true) === 1
    const sampleRate = view.getUint32(8, true) || undefined
    const bitDepth = view.getUint32(12, true) || undefined
    const segmentStart = view.getFloat64(16, true)
    return {
      success: true,
      buffer: raw.slice(24),
      sampleRate,
      bitDepth,
      segmented,
      segmentStart
    }
  },
  extractPlaylistThumbnail: (playlistName) =>
    invoke('music_extract_playlist_thumbnail', { playlistName }),
  fetchMusixmatchLyrics: (title, artist, album, duration) =>
    invoke('music_fetch_online_lyrics', { title, artist, album, duration }),
  fetchLrclibLyrics: (title, artist, album, duration) =>
    invoke('music_fetch_online_lyrics', { title, artist, album, duration }),
  importLocalFiles: (targetFolder, existingTracks) =>
    invoke('music_import_local_files', { targetFolder, existingTracks }),
  onGlobalShortcut: createEventListener<string>('global-shortcut'),
  getTrackCover: (filePath) => invoke('music_get_track_cover', { filePath }),
  getOriginalTrackCover: (filePath, size) =>
    invoke('music_get_original_track_cover', { filePath, size }),
  getStreamPort: () => invoke('music_get_stream_port'),
  getStreamPortSync: () => (window as any).__MEIS_STREAM_PORT__ || 0,
  checkLocalAudioFile: (filePath) => invoke('music_check_local_audio_file', { filePath }),
  onDownloadProgress: createEventListener<any>('download-progress'),
  updateTrayConfig: (config) => invoke('music_update_tray_config', { config }),
  toggleMiniPlayer: (isMini) => invoke('music_toggle_mini_player', { isMini }),
  createPlaylist: (playlistName) => invoke('music_create_playlist', { playlistName }),
  deletePlaylist: (playlistName) => invoke('music_delete_playlist', { playlistName }),
  deleteTrack: (trackPath, deletePermanently) =>
    invoke('music_delete_track', { trackPath, deletePermanently }),
  deleteTracks: (trackPaths, deletePermanently) =>
    invoke('music_delete_track', { trackPath: trackPaths, deletePermanently }),
  showInFolder: (filePath) => invoke('music_show_in_folder', { filePath }),
  addTrackToPlaylist: (playlistName, trackPath) =>
    invoke('music_add_track_to_playlist', { playlistName, trackPath }),
  forceGC: () => invoke('music_force_gc'),
  searchOnline: (query) => invoke('music_search_online', { query }),
  getStreamUrl: (track) => invoke('music_get_stream_url', { track }),
  downloadOnline: (track) => invoke('music_download_online', { track }),
  ytmLogin: () => invoke('music_ytm_login'),
  ytmLogout: () => invoke('music_ytm_logout'),
  scLogin: () => invoke('music_sc_login'),
  scLogout: () => invoke('music_sc_logout'),
  getScUser: () => invoke('music_get_sc_user'),
  getScDashboard: (genre) => invoke('music_get_sc_dashboard', { genre }),
  searchScOnline: (query) => invoke('music_search_sc_online', { query }),
  getScPlaylist: (playlistId) => invoke('music_get_sc_playlist', { playlistId }),
  getHomeDashboard: () => invoke('music_get_home_dashboard'),
  logWatchHistory: (videoId) => invoke('music_log_watch_history', { videoId }),
  getUpNext: (videoId) => invoke('music_get_up_next', { videoId }),
  getYtmPlaylist: (playlistId) => invoke('music_get_ytm_playlist', { playlistId }),
  getYtmArtist: (artistId) => invoke('music_get_ytm_artist', { artistId }),
  preloadStream: (targetId) => invoke('music_preload_stream', { targetId }),

  // BASS & Bit-Perfect Audio API
  bassPlay: (url, deviceIdOrCrossfade, exclusive, startTime, endTime) =>
    invoke('bass_play', { url, deviceIdOrCrossfade, exclusive, startTime, endTime }),
  bassSetGapless: (enabled) => invoke('bass_set_gapless', { enabled }),
  bassPreloadNext: (filePath, startTime, endTime) =>
    invoke('bass_preload_next', { filePath, startTime, endTime }),
  bassResume: () => invoke('bass_resume'),
  bassPause: () => invoke('bass_pause'),
  bassStop: () => invoke('bass_stop'),
  bassSeek: (pos, mode = 'absolute') => invoke('bass_seek', { pos, mode }),
  bassSetVolume: (vol) => invoke('bass_set_volume', { vol }),
  bassSetEqualizer: (bands, preamp) => invoke('bass_set_equalizer', { bands, preamp }),
  setBitPerfect: (val, currentVol, outputType) =>
    invoke('bass_set_bit_perfect', { val, currentVol, outputType }),
  setBassBitPerfect: (val, currentVol, outputType) =>
    invoke('bass_set_bit_perfect', { val, currentVol, outputType }),
  setBitPerfectOutputType: (type) => invoke('bass_set_output_type', { outputType: type }),
  setAudioDevice: (deviceId) => invoke('music_set_audio_device', { deviceId }),
  getAudioDevices: (type) => invoke('music_get_audio_devices', { outputType: type }),

  onBassTime: createEventListener<number>('bass:time'),
  onBassDuration: createEventListener<number>('bass:duration'),
  onBassPaused: createEventListener<boolean>('bass:paused'),
  onBassEnded: createEventListener<void>('bass:ended'),
  onBassError: createEventListener<string>('bass:error'),
  onBassAudioParams: createEventListener<any>('bass:audio-out-params'),
  onBassGaplessTransition: createEventListener<{ nextPath: string; nextInfo: any }>(
    'bass:gapless-transition'
  ),

  // SQLite QoL & Library Features
  getWaveformPeaks: (filePath, numPeaks, startTime, endTime) =>
    invoke('music_get_waveform_peaks', { filePath, numPeaks, startTime, endTime }),
  convertAudioTrack: (track, targetFormat) =>
    invoke('music_convert_audio_track', { track, targetFormat }),
  getFavorites: () => invoke('music_get_favorites'),
  toggleFavorite: (filePath, isFavorite) =>
    invoke('music_toggle_favorite', { filePath, isFavorite }),
  getLyricOffsets: () => invoke('music_get_lyric_offsets'),
  setLyricOffset: (filePath, offsetSec) =>
    invoke('music_set_lyric_offset', { filePath, offsetSec }),
  getSmartPlaylists: () => invoke('music_get_smart_playlists'),
  saveSmartPlaylist: (playlist) => invoke('music_save_smart_playlist', { playlist }),
  deleteSmartPlaylist: (id) => invoke('music_delete_smart_playlist', { id }),
  saveUserPlaylist: (playlist) => invoke('music_save_user_playlist', { playlist }),
  onLibraryFsChanged: createEventListener<{ eventType: string; filename: string }>(
    'library:fs-changed'
  ),

  // Legacy aliases
  mpvPlay: (url, crossfade) => invoke('bass_play', { url, deviceIdOrCrossfade: crossfade }),
  mpvResume: () => invoke('bass_resume'),
  mpvPause: () => invoke('bass_pause'),
  mpvStop: () => invoke('bass_stop'),
  mpvSeek: (pos, mode = 'absolute') => invoke('bass_seek', { pos, mode }),
  mpvSetVolume: (vol) => invoke('bass_set_volume', { vol }),
  mpvSetEqualizer: (bands, preamp) => invoke('bass_set_equalizer', { bands, preamp }),
  onMpvTime: createEventListener<number>('bass:time'),
  onMpvDuration: createEventListener<number>('bass:duration'),
  onMpvPaused: createEventListener<boolean>('bass:paused'),
  onMpvEnded: createEventListener<void>('bass:ended'),
  onMpvError: createEventListener<string>('bass:error'),
  onMpvAudioParams: createEventListener<any>('bass:audio-out-params'),

  getThemeColorsCache: () => invoke('music_get_theme_colors_cache'),
  cacheThemeColors: (trackPath, colors) =>
    invoke('music_cache_theme_colors', { trackPath, colors }),
  clearMemoryCache: () => invoke('app_clear_memory_cache'),
  metricsAppendRenderer: (payload) => invoke('metrics_append_renderer', { payload }),
  metricsLogNow: (reason) => invoke('metrics_log_now', { reason }),
  getCacheStats: () => invoke('cache_get_stats'),
  clearCache: (targets) => invoke('cache_clear', { targets }),
  clearWebFrameCache: () => {
    try {
      if (typeof (globalThis as any).gc === 'function') {
        ;(globalThis as any).gc()
      }
    } catch (_) {}
  },
  forceRendererGC: () => {
    try {
      if (typeof (globalThis as any).gc === 'function') {
        ;(globalThis as any).gc()
      }
    } catch (_) {}
  },
  onDeepClean: createEventListener<void>('app:onDeepClean'),
  onNavBack: createEventListener<void>('nav:back'),
  onNavForward: createEventListener<void>('nav:forward'),

  discordUpdatePresence: (payload) => invoke('discord_update_presence', { payload }),
  discordClearPresence: () => invoke('discord_clear_presence'),
  discordUpdateConfig: (config) => invoke('discord_update_config', { config }),
  discordGetStatus: () => invoke('discord_get_status'),

  soulseekLogin: (credentials) => invoke('soulseek_login', { credentials }),
  soulseekLogout: () => invoke('soulseek_logout'),
  soulseekGetStatus: () => invoke('soulseek_get_status'),
  soulseekSearch: (query, timeout) => invoke('soulseek_search', { query, timeout }),
  soulseekDownload: (item) => invoke('soulseek_download', { item }),
  soulseekCancelDownload: (id) => invoke('soulseek_cancel_download', { id }),
  soulseekSelectDownloadFolder: () => invoke('soulseek_select_download_folder'),
  soulseekSetDownloadFolder: (folder) => invoke('soulseek_set_download_folder', { folder }),
  soulseekOpenDownloadFolder: () => invoke('soulseek_open_download_folder'),
  soulseekClearCompletedDownloads: () => invoke('soulseek_clear_completed_downloads'),
  onSoulseekStatusChanged: createEventListener<any>('soulseek:status-changed'),
  onSoulseekDownloadProgress: createEventListener<any>('soulseek:download-progress'),
  onSoulseekDownloadCompleted: createEventListener<any>('soulseek:download-completed'),

  recordPlayEvent: (event) => invoke('music_record_play_event', { event }),
  updatePlayEventDuration: (data) => invoke('music_update_play_event_duration', { data }),
  getAdvancedStats: (rangeDays) => invoke('music_get_advanced_stats', { rangeDays }),

  updaterGetStatus: () => invoke('updater_get_status'),
  updaterCheck: () => invoke('updater_check'),
  updaterDownload: () => invoke('updater_download'),
  updaterInstall: () => invoke('updater_install'),
  onUpdaterStatusChanged: createEventListener<any>('updater:status-changed')
}

export function initTauriBridge(): void {
  if (typeof window !== 'undefined' && isTauriEnv() && !window.api) {
    window.api = tauriApi
    // Keep globalStreamPort synchronized if stream port arrives via event
    listen<number>('stream:port-ready', (ev) => {
      ;(window as any).__MEIS_STREAM_PORT__ = ev.payload
    }).catch(() => {})
  }
}

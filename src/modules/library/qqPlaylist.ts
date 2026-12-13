import { invoke } from '@tauri-apps/api/core'

interface QqPlaylistDetail {
  name: string
  coverUrl: string
  trackCount: number
  playCount: number
  description: string
  creator: string
  songs: Array<{
    id: number
    mid: string
    name: string
    artists: string[]
    album: { name: string }
    durationMs: number
    coverUrl: string
  }>
}

export function getQqPlaylistDetail(playlistId: number, dirId: number) {
  return invoke<QqPlaylistDetail>('get_qq_playlist_detail', { playlistId, dirId })
}

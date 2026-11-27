import React, { useEffect, useState } from 'react'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { isTauriEnv } from '../bridge/tauriBridge'

export const TauriTitleBarControls: React.FC = () => {
  const [isMaximized, setIsMaximized] = useState(false)

  useEffect(() => {
    if (!isTauriEnv()) return
    const appWindow = getCurrentWindow()
    let unlisten: (() => void) | undefined

    appWindow
      .isMaximized()
      .then(setIsMaximized)
      .catch(() => {})

    appWindow
      .onResized(() => {
        appWindow
          .isMaximized()
          .then(setIsMaximized)
          .catch(() => {})
      })
      .then((fn) => {
        unlisten = fn
      })
      .catch(() => {})

    return () => {
      unlisten?.()
    }
  }, [])

  if (!isTauriEnv()) return null

  const appWindow = getCurrentWindow()

  return (
    <div
      className="ml-auto flex items-center h-8 -mr-3 select-none"
      style={{ WebkitAppRegion: 'no-drag' } as any}
      data-tauri-drag-region="false"
    >
      <button
        type="button"
        onClick={() => appWindow.minimize()}
        className="w-11 h-8 flex items-center justify-center text-white/80 hover:text-white hover:bg-white/10 transition-colors"
        aria-label="Minimize"
      >
        <svg width="10" height="1" viewBox="0 0 10 1" fill="currentColor">
          <rect width="10" height="1" />
        </svg>
      </button>
      <button
        type="button"
        onClick={() => appWindow.toggleMaximize()}
        className="w-11 h-8 flex items-center justify-center text-white/80 hover:text-white hover:bg-white/10 transition-colors"
        aria-label={isMaximized ? 'Restore' : 'Maximize'}
      >
        {isMaximized ? (
          <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1">
            <rect x="0.5" y="2.5" width="7" height="7" />
            <path d="M2.5 2.5V0.5H9.5V7.5H7.5" />
          </svg>
        ) : (
          <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1">
            <rect x="0.5" y="0.5" width="9" height="9" />
          </svg>
        )}
      </button>
      <button
        type="button"
        onClick={() => appWindow.close()}
        className="w-11 h-8 flex items-center justify-center text-white/80 hover:text-white hover:bg-[#e81123] transition-colors"
        aria-label="Close"
      >
        <svg width="10" height="10" viewBox="0 0 10 10" stroke="currentColor" strokeWidth="1.2">
          <line x1="1" y1="1" x2="9" y2="9" />
          <line x1="9" y1="1" x2="1" y2="9" />
        </svg>
      </button>
    </div>
  )
}

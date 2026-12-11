import React, { lazy, Suspense } from 'react'
import ReactDOM from 'react-dom/client'
import './index.css'
import './i18n'
import { stageLegacyRecentSearches } from './lib/recent_searches'
import { readSnapshotPreviewState } from './lib/snapshot_preview'

const App = lazy(() => import('./App.jsx'))
const SnapshotPreviewStandalone = lazy(() => import('./components/SnapshotPreviewStandalone.jsx'))
const SettingsWindow = lazy(() => import('./components/settings/SettingsWindow.jsx'))

const params = new URLSearchParams(window.location.search)
if (!params.has('window')) stageLegacyRecentSearches()
readSnapshotPreviewState()
const RootComponent = params.get('window') === 'snapshot-preview'
  ? SnapshotPreviewStandalone
  : params.get('window') === 'settings' ? SettingsWindow : App

ReactDOM.createRoot(document.getElementById('root')).render(
  <React.StrictMode>
    <Suspense fallback={null}>
      <RootComponent />
    </Suspense>
  </React.StrictMode>,
)

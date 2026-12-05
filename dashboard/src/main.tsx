import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { selectBackend } from './api/select';
import { data, initApp, ui } from './state/app';
import { App } from './ui/App';
import './styles.css';

document.documentElement.dataset.theme = ui.get().theme;

selectBackend().then((backend) => {
  initApp(backend);
  // ?debug exposes the stores for inspection from the console / test scripts.
  if (new URLSearchParams(location.search).has('debug')) {
    (window as unknown as { __routerlab: unknown }).__routerlab = { data: () => data().get(), ui: () => ui.get() };
  }
  createRoot(document.getElementById('root')!).render(
    <StrictMode>
      <App />
    </StrictMode>,
  );
});

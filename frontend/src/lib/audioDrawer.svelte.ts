// Состояние drawer'а выбора аудиодорожки плеера. Вынесено из VideoPlayer в модуль,
// потому что роутеру нужно видеть его при popstate: на ТВ-оболочках (webOS/Android)
// Back может приходить как history-навигация webview'а мимо keydown-хендлеров —
// роутер отменяет такую навигацию и закрывает панель вместо выхода из просмотра.
export const audioDrawer = $state({
  open: false,
  // Мгновение последнего закрытия: popstate от webview'а может прийти уже после того,
  // как keydown-хендлер плеера закрыл панель — роутер должен отменить навигацию
  // и в этом окне.
  closedAt: 0,
});

export const openAudioDrawerState = () => {
  audioDrawer.open = true;
};

export const closeAudioDrawerState = () => {
  if (audioDrawer.open) audioDrawer.closedAt = Date.now();
  audioDrawer.open = false;
};
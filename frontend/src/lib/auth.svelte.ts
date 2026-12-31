import { apiClient } from '../api/client';
import type { LoginRequest, RegisterRequest, AuthResponse } from '../types';

class Auth {
  isAuthenticated = $state(false);
  user = $state<{ id: number; username: string } | null>(null);
  loading = $state(true);
  // Вошли через доверие к домашней сети: вход, выход и сопряжение ТВ не нужны
  lan = $state(false);

  constructor() {
    this.init();
  }

  private async init() {
    // Вернулись с SSO-колбэка: токен в параметре URL, в history не оставляем
    if (this.consumeSsoToken()) {
      this.loading = false;
      return;
    }
    // Сначала домашняя сеть — тогда экрана входа нет вовсе.
    // Отказ тут 403, а не 401, так что сохранённый токен не сбрасывается
    if (!(await this.tryLan()) && localStorage.getItem('auth_token')) {
      // Валидность не проверяем: первый же 401 сбросит токен и вернёт на логин
      this.isAuthenticated = true;
      // Ошибку глотаем: невалидный токен и так вернёт на логин через 401-обработчик
      apiClient.refreshToken().then((r) => this.apply(r), () => {});
    }
    this.loading = false;
  }

  /// Разово забирает `sso_token` из URL (редирект с `/api/auth/sso/callback`)
  private consumeSsoToken(): boolean {
    const url = new URL(window.location.href);
    const token = url.searchParams.get('sso_token');
    if (!token) return false;
    url.searchParams.delete('sso_token');
    window.history.replaceState(null, '', url.toString());
    apiClient.setToken(token);
    this.isAuthenticated = true;
    // Имя пользователя доберём продлением: без него в шапке пусто
    apiClient.refreshToken().then((r) => this.apply(r), () => {});
    return true;
  }

  private apply(response: AuthResponse) {
    this.isAuthenticated = true;
    this.user = { id: response.user_id, username: response.username };
  }

  async login(data: LoginRequest) {
    this.apply(await apiClient.login(data));
  }

  async tryLan(): Promise<boolean> {
    try {
      this.apply(await apiClient.lanLogin());
      this.lan = true;
      return true;
    } catch {
      return false;
    }
  }

  loginWithResponse(response: AuthResponse) {
    this.apply(response);
  }

  async register(data: RegisterRequest) {
    this.apply(await apiClient.register(data));
  }

  logout() {
    apiClient.clearToken();
    this.isAuthenticated = false;
    this.user = null;
  }
}

export const auth = new Auth();

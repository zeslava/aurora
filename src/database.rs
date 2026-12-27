use crate::models::{
    AudioTrack, ContinueWatchingItem, Episode, Library, MediaFile, MediaFileInfo, MediaItem,
    MediaType, PlaybackState, TmdbInfo,
};
use crate::tmdb::TmdbMatch;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sqlx::{
    Row,
    sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions},
};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// База данных
#[derive(Clone)]
pub struct Database {
    pub pool: SqlitePool,
}

/// Кандидат prewarm-очереди карт сегментов: всё, что нужно для вычисления профиля
/// и построения карты **без** резолва медиа-сущности (задача 3).
pub struct PrewarmCandidate {
    pub id: u64,
    pub file_path: PathBuf,
    pub duration: Option<u64>,
    /// Момент добавления файла — начало отсчёта метрики времени готовности (задача 6).
    pub created_at: DateTime<Utc>,
    pub video_codec: Option<String>,
    pub pix_fmt: Option<String>,
    pub field_order: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_tracks: Vec<AudioTrack>,
}

impl Database {
    /// Создает новое подключение к базе данных
    pub async fn new(database_url: &str) -> Result<Self> {
        // Убираем префикс "sqlite:" если он есть
        let db_path_str = database_url.strip_prefix("sqlite:").unwrap_or(database_url);

        // Убираем "./" в начале пути, если есть
        let db_path_str = db_path_str.strip_prefix("./").unwrap_or(db_path_str);

        // Разрешаем путь (преобразуем относительный в абсолютный)
        let db_path = if Path::new(db_path_str).is_absolute() {
            Path::new(db_path_str).to_path_buf()
        } else {
            std::env::current_dir()
                .context("Не удалось получить текущую директорию")?
                .join(db_path_str)
        };

        // Создаем родительскую директорию, если она не существует
        if let Some(parent) = db_path.parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent).context(format!(
                "Не удалось создать директорию для БД: {:?}",
                parent
            ))?;
        }

        // Преобразуем путь в строку для sqlx
        let db_path_str = db_path
            .to_str()
            .context("Путь к БД содержит недопустимые символы")?;

        // Настраиваем опции подключения
        let connect_options = SqliteConnectOptions::from_str(&format!("sqlite:{}", db_path_str))?
            .create_if_missing(true);

        // Подключаемся к БД
        let pool = SqlitePoolOptions::new()
            .connect_with(connect_options)
            .await
            .context(format!(
                "Не удалось подключиться к базе данных: {}",
                db_path_str
            ))?;

        Ok(Database { pool })
    }

    /// Выполняет миграции
    pub async fn run_migrations(&self) -> Result<()> {
        // Миграции вшиты в бинарь на этапе компиляции: рабочая директория рантайма не важна.
        sqlx::migrate!("./migrations")
            .run(&self.pool)
            .await
            .context("Ошибка при выполнении миграций")?;
        Ok(())
    }

    /// Создает библиотеку
    pub async fn create_library(
        &self,
        name: &str,
        path: &Path,
        library_type: &MediaType,
    ) -> Result<u64> {
        let type_str = match library_type {
            MediaType::Movie => "movie",
            MediaType::TvSeries => "tv",
        };

        let result =
            sqlx::query("INSERT INTO libraries (name, path, type) VALUES (?, ?, ?) RETURNING id")
                .bind(name)
                .bind(path.to_string_lossy().as_ref())
                .bind(type_str)
                .fetch_one(&self.pool)
                .await
                .context("Не удалось создать библиотеку")?;

        Ok(result.get::<i64, _>(0) as u64)
    }

    /// Получает все библиотеки
    pub async fn get_libraries(&self) -> Result<Vec<Library>> {
        let rows = sqlx::query("SELECT id, name, path, type FROM libraries")
            .fetch_all(&self.pool)
            .await
            .context("Не удалось получить библиотеки")?;

        let libraries: Result<Vec<Library>> = rows
            .into_iter()
            .map(|row| {
                let id = row.get::<i64, _>(0) as u64;
                let name = row.get::<String, _>(1);
                let path_str = row.get::<String, _>(2);
                let type_str = row.get::<String, _>(3);

                let library_type = match type_str.as_str() {
                    "movie" => MediaType::Movie,
                    "tv" => MediaType::TvSeries,
                    _ => MediaType::Movie,
                };

                Ok(Library {
                    id,
                    name,
                    path: PathBuf::from(path_str),
                    library_type,
                })
            })
            .collect();

        libraries
    }

    /// Вставляет физический файл, возвращает его id
    pub async fn insert_media_file(&self, file: &MediaFile) -> Result<u64> {
        let result = sqlx::query(
            "INSERT INTO media_files (file_path, duration, resolution, video_codec, audio_codec, video_bitrate, pix_fmt, field_order, audio_tracks)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(file.file_path.to_string_lossy().as_ref())
        .bind(file.duration.map(|d| d as i64))
        .bind(&file.resolution)
        .bind(&file.video_codec)
        .bind(&file.audio_codec)
        .bind(file.video_bitrate.map(|b| b as i64))
        .bind(&file.pix_fmt)
        .bind(&file.field_order)
        .bind(audio_tracks_to_json(&file.audio_tracks))
        .fetch_one(&self.pool)
        .await
        .context("Не удалось вставить медиафайл")?;

        Ok(result.get::<i64, _>(0) as u64)
    }

    /// Проверяет, есть ли уже файл с таким путём
    pub async fn media_file_exists(&self, file_path: &Path) -> Result<bool> {
        let result = sqlx::query("SELECT COUNT(*) FROM media_files WHERE file_path = ?")
            .bind(file_path.to_string_lossy().as_ref())
            .fetch_one(&self.pool)
            .await
            .context("Не удалось проверить существование файла")?;

        let count: i64 = result.get(0);
        Ok(count > 0)
    }

    /// id уже известного файла по пути
    pub async fn media_file_id(&self, file_path: &Path) -> Result<Option<u64>> {
        let row = sqlx::query("SELECT id FROM media_files WHERE file_path = ?")
            .bind(file_path.to_string_lossy().as_ref())
            .fetch_optional(&self.pool)
            .await
            .context("Не удалось найти файл")?;

        Ok(row.map(|r| r.get::<i64, _>(0) as u64))
    }

    /// Перепривязывает уже известный файл-эпизод к сериалу и номерам,
    /// которые выдал текущий парсер. Возвращает true при изменении.
    pub async fn relink_episode(
        &self,
        file_id: u64,
        series_id: &str,
        season_number: u32,
        episode_number: u32,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE episodes
             SET series_id = ?, season_number = ?, episode_number = ?
             WHERE file_id = ?
               AND (series_id <> ? OR season_number <> ? OR episode_number <> ?)",
        )
        .bind(series_id)
        .bind(season_number as i64)
        .bind(episode_number as i64)
        .bind(file_id as i64)
        .bind(series_id)
        .bind(season_number as i64)
        .bind(episode_number as i64)
        .execute(&self.pool)
        .await
        .context("Не удалось перепривязать эпизод")?;

        Ok(result.rows_affected() > 0)
    }

    /// Есть ли эпизод, привязанный к этому файлу
    pub async fn episode_exists_for_file(&self, file_id: u64) -> Result<bool> {
        let row = sqlx::query("SELECT COUNT(*) FROM episodes WHERE file_id = ?")
            .bind(file_id as i64)
            .fetch_one(&self.pool)
            .await
            .context("Не удалось проверить эпизод по файлу")?;

        Ok(row.get::<i64, _>(0) > 0)
    }

    /// Обновляет название/год фильма по пути файла, если парсер выдал другое значение.
    /// Сбрасывает отметку TMDB, чтобы метаданные перезапросились. Возвращает true при изменении.
    pub async fn refresh_movie_title(
        &self,
        file_path: &Path,
        title: &str,
        year: Option<u32>,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE media_items
             SET title = ?, year = ?, tmdb_synced_at = NULL
             WHERE file_id = (SELECT id FROM media_files WHERE file_path = ?)
               AND (title <> ? OR year IS NOT ?)",
        )
        .bind(title)
        .bind(year.map(|y| y as i64))
        .bind(file_path.to_string_lossy().as_ref())
        .bind(title)
        .bind(year.map(|y| y as i64))
        .execute(&self.pool)
        .await
        .context("Не удалось обновить название фильма")?;

        Ok(result.rows_affected() > 0)
    }

    /// Удаляет из БД файлы библиотеки, которых больше нет на диске.
    /// `present` — пути, найденные текущим сканированием этой библиотеки.
    /// Каскадом уходят эпизоды и прогресс просмотра; осиротевшие фильмы и
    /// сериалы без эпизодов подчищаются следом. Возвращает число удалённых файлов.
    pub async fn prune_missing_files(
        &self,
        library_path: &std::path::Path,
        present: &std::collections::HashSet<PathBuf>,
    ) -> Result<u64> {
        // Префикс с разделителем, чтобы "/media/tv" не зацепил "/media/tv2"
        let prefix = format!("{}/", library_path.to_string_lossy().trim_end_matches('/'));

        let rows = sqlx::query("SELECT id, file_path FROM media_files")
            .fetch_all(&self.pool)
            .await
            .context("Не удалось получить файлы библиотеки")?;

        let stale: Vec<i64> = rows
            .into_iter()
            .filter_map(|r| {
                let raw = r.get::<String, _>(1);
                if !raw.starts_with(&prefix) {
                    return None;
                }
                (!present.contains(&PathBuf::from(raw))).then(|| r.get::<i64, _>(0))
            })
            .collect();

        if stale.is_empty() {
            return Ok(0);
        }

        let mut deleted = 0u64;
        for chunk in stale.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!("DELETE FROM media_files WHERE id IN ({placeholders})");
            let mut query = sqlx::query(&sql);
            for id in chunk {
                query = query.bind(id);
            }
            deleted += query
                .execute(&self.pool)
                .await
                .context("Не удалось удалить исчезнувшие файлы")?
                .rows_affected();
        }

        self.cleanup_orphans().await?;

        Ok(deleted)
    }

    /// Удаляет фильмы без файла и сериалы без эпизодов
    pub async fn cleanup_orphans(&self) -> Result<u64> {
        // Фильм без файла, либо фильм, чей файл после переcканирования стал эпизодом:
        // парсер имён поумнел, и старая карточка осталась дублем рядом с сериалом.
        // Прогресс просмотра живёт на file_id, поэтому при удалении карточки не теряется.
        let movies = sqlx::query(
            "DELETE FROM media_items
             WHERE media_type = 'movie'
               AND (file_id IS NULL
                    OR EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = media_items.file_id))",
        )
        .execute(&self.pool)
        .await
        .context("Не удалось удалить фильмы без файлов")?
        .rows_affected();

        let series = sqlx::query(
            "DELETE FROM media_items
             WHERE media_type = 'tv'
               AND NOT EXISTS (SELECT 1 FROM episodes e WHERE e.series_id = media_items.id)",
        )
        .execute(&self.pool)
        .await
        .context("Не удалось удалить сериалы без эпизодов")?
        .rows_affected();

        Ok(movies + series)
    }

    /// Резолвит физический файл по id медиа (сначала как эпизод, затем как фильм).
    /// Используется стримингом и прогрессом.
    pub async fn resolve_media_file(&self, id: &str) -> Result<Option<MediaFile>> {
        let row = sqlx::query(&format!(
            "SELECT {FILE_COLUMNS}
             FROM media_files mf JOIN episodes e ON e.file_id = mf.id WHERE e.id = ?
             UNION ALL
             SELECT {FILE_COLUMNS}
             FROM media_files mf JOIN media_items mi ON mi.file_id = mf.id WHERE mi.id = ?
             LIMIT 1"
        ))
        .bind(id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("Не удалось резолвить медиафайл")?;

        Ok(row.map(row_to_media_file))
    }

    /// Возвращает закэшированную карту сегментов (JSON границ) или None.
    pub async fn get_segment_map(&self, file_id: u64, profile: &str) -> Result<Option<String>> {
        let row = sqlx::query(
            "SELECT boundaries FROM media_file_segments WHERE file_id = ? AND profile = ?",
        )
        .bind(file_id as i64)
        .bind(profile)
        .fetch_optional(&self.pool)
        .await
        .context("Не удалось прочитать карту сегментов")?;

        Ok(row.map(|r| r.get::<String, _>("boundaries")))
    }

    /// Сохраняет карту сегментов; при повторе перезаписывает (INSERT OR REPLACE).
    pub async fn save_segment_map(
        &self,
        file_id: u64,
        profile: &str,
        boundaries: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT OR REPLACE INTO media_file_segments (file_id, profile, boundaries) VALUES (?, ?, ?)",
        )
        .bind(file_id as i64)
        .bind(profile)
        .bind(boundaries)
        .execute(&self.pool)
        .await
        .context("Не удалось сохранить карту сегментов")?;

        Ok(())
    }

    /// Вставляет медиа элемент (фильм или контейнер-сериал)
    pub async fn insert_media_item(
        &self,
        library_id: Option<u64>,
        title: &str,
        year: Option<u32>,
        media_type: &MediaType,
        file_id: Option<u64>,
    ) -> Result<String> {
        let type_str = media_type_str(media_type);
        let id = new_entity_id();

        sqlx::query(
            "INSERT INTO media_items (id, library_id, title, year, media_type, file_id)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(library_id.map(|id| id as i64))
        .bind(title)
        .bind(year.map(|y| y as i64))
        .bind(type_str)
        .bind(file_id.map(|id| id as i64))
        .execute(&self.pool)
        .await
        .context("Не удалось вставить медиа элемент")?;

        Ok(id)
    }

    /// Ищет сериал по названию в библиотеке (для дедупликации при сканировании)
    pub async fn find_series_by_title(
        &self,
        library_id: Option<u64>,
        title: &str,
    ) -> Result<Option<String>> {
        let row = sqlx::query(
            "SELECT id FROM media_items
             WHERE media_type = 'tv' AND title = ? AND library_id IS ?",
        )
        .bind(title)
        .bind(library_id.map(|id| id as i64))
        .fetch_optional(&self.pool)
        .await
        .context("Не удалось найти сериал")?;

        Ok(row.map(|r| r.get::<String, _>(0)))
    }

    /// Получает медиа элементы с фильтрацией
    pub async fn get_media_items(&self, media_type: Option<&MediaType>) -> Result<Vec<MediaItem>> {
        let base = format!(
            "SELECT mi.id, mi.library_id, COALESCE(mi.custom_title, mi.tmdb_title, mi.title), COALESCE(mi.year, mi.tmdb_year), mi.media_type, mi.created_at, {FILE_COLUMNS}, {TMDB_COLUMNS}, mi.custom_title, mi.tmdb_end_year, mi.tmdb_ongoing \
             FROM media_items mi LEFT JOIN media_files mf ON mi.file_id = mf.id"
        );

        let filtered = format!("{base} WHERE mi.media_type = ?");
        let query = if let Some(mt) = media_type {
            sqlx::query(&filtered).bind(media_type_str(mt))
        } else {
            sqlx::query(&base)
        };

        let rows = query
            .fetch_all(&self.pool)
            .await
            .context("Не удалось получить медиа элементы")?;

        Ok(rows.into_iter().map(row_to_media_item).collect())
    }

    /// Получает эпизод по ID (используется тестом на непересечение id с фильмами)
    #[cfg(test)]
    pub async fn get_episode_by_id(&self, episode_id: &str) -> Result<Option<Episode>> {
        let row = sqlx::query(&format!(
            "SELECT e.id, e.series_id, e.season_number, e.episode_number, e.title, e.created_at, {FILE_COLUMNS}
             FROM episodes e JOIN media_files mf ON e.file_id = mf.id
             WHERE e.id = ?"
        ))
        .bind(episode_id)
        .fetch_optional(&self.pool)
        .await
        .context("Не удалось получить эпизод")?;

        Ok(row.map(row_to_episode))
    }

    /// Вставляет эпизод
    pub async fn insert_episode(
        &self,
        series_id: &str,
        season_number: u32,
        episode_number: u32,
        title: Option<&str>,
        file_id: u64,
    ) -> Result<String> {
        let id = new_entity_id();

        sqlx::query(
            "INSERT INTO episodes (id, series_id, season_number, episode_number, title, file_id)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(series_id)
        .bind(season_number as i64)
        .bind(episode_number as i64)
        .bind(title)
        .bind(file_id as i64)
        .execute(&self.pool)
        .await
        .context("Не удалось вставить эпизод")?;

        Ok(id)
    }

    /// Получает эпизоды сериала
    pub async fn get_episodes(&self, series_id: &str) -> Result<Vec<Episode>> {
        let rows = sqlx::query(&format!(
            "SELECT e.id, e.series_id, e.season_number, e.episode_number, e.title, e.created_at, {FILE_COLUMNS}
             FROM episodes e JOIN media_files mf ON e.file_id = mf.id
             WHERE e.series_id = ?
             ORDER BY e.season_number, e.episode_number"
        ))
        .bind(series_id)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить эпизоды")?;

        Ok(rows.into_iter().map(row_to_episode).collect())
    }

    /// Обновляет или создает состояние просмотра (по файлу)
    pub async fn upsert_playback_state(
        &self,
        user_id: u64,
        file_id: u64,
        position: u64,
        completed: bool,
        last_watched: Option<DateTime<Utc>>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO playback_state (user_id, file_id, position, completed, last_watched)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(user_id, file_id)
             DO UPDATE SET position = ?, completed = ?, last_watched = ?",
        )
        .bind(user_id as i64)
        .bind(file_id as i64)
        .bind(position as i64)
        .bind(completed)
        .bind(last_watched.map(|dt| dt.to_rfc3339()))
        .bind(position as i64)
        .bind(completed)
        .bind(last_watched.map(|dt| dt.to_rfc3339()))
        .execute(&self.pool)
        .await
        .context("Не удалось обновить состояние просмотра")?;

        Ok(())
    }

    /// Сериал просмотрен, только если досмотрены все его эпизоды во всех сезонах.
    /// Позиции у контейнера нет; хвост в 60 секунд считаем как на экране эпизодов.
    pub async fn get_series_playback_state(
        &self,
        user_id: u64,
        series_id: &str,
    ) -> Result<Option<PlaybackState>> {
        let row = sqlx::query(
            "SELECT COUNT(ps.file_id),
                    MIN(CASE WHEN ps.completed = 1 OR
                             (mf.duration > 0 AND ps.position >= mf.duration - 60)
                        THEN 1 ELSE 0 END),
                    MAX(ps.last_watched)
             FROM episodes e
             JOIN media_files mf ON mf.id = e.file_id
             LEFT JOIN playback_state ps ON ps.file_id = e.file_id AND ps.user_id = ?
             WHERE e.series_id = ?",
        )
        .bind(user_id as i64)
        .bind(series_id)
        .fetch_one(&self.pool)
        .await
        .context("Не удалось получить состояние просмотра сериала")?;

        if row.get::<i64, _>(0) == 0 {
            return Ok(None);
        }

        Ok(Some(PlaybackState {
            user_id,
            media_id: series_id.to_string(),
            position: 0,
            completed: row.get::<Option<bool>, _>(1).unwrap_or(false),
            last_watched: row
                .get::<Option<String>, _>(2)
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|dt| dt.with_timezone(&Utc)),
        }))
    }

    /// Получает состояние просмотра по файлу.
    /// `media_id` в результате — это переданный `media_id` (эхо для фронтенда).
    pub async fn get_playback_state(
        &self,
        user_id: u64,
        file_id: u64,
        media_id: String,
    ) -> Result<Option<PlaybackState>> {
        let row = sqlx::query(
            "SELECT position, completed, last_watched
             FROM playback_state
             WHERE user_id = ? AND file_id = ?",
        )
        .bind(user_id as i64)
        .bind(file_id as i64)
        .fetch_optional(&self.pool)
        .await
        .context("Не удалось получить состояние просмотра")?;

        if let Some(row) = row {
            let position = row.get::<i64, _>(0) as u64;
            let completed = row.get::<bool, _>(1);
            let last_watched: Option<DateTime<Utc>> = row
                .get::<Option<String>, _>(2)
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|dt| dt.with_timezone(&Utc));

            Ok(Some(PlaybackState {
                user_id,
                media_id,
                position,
                completed,
                last_watched,
            }))
        } else {
            Ok(None)
        }
    }

    /// «Продолжить просмотр»: незавершённые фильмы (0 < position < duration) и по одному
    /// эпизоду на сериал (недосмотренный или следующий за досмотренным),
    /// отсортированные по времени просмотра.
    pub async fn get_continue_watching(
        &self,
        user_id: u64,
        limit: i64,
    ) -> Result<Vec<ContinueWatchingItem>> {
        // Фильмы
        let movie_rows = sqlx::query(
            "SELECT mi.id, COALESCE(mi.custom_title, mi.tmdb_title, mi.title), ps.position, mf.duration, ps.last_watched, mi.poster_file, mi.backdrop_file
             FROM playback_state ps
             JOIN media_files mf ON mf.id = ps.file_id
             JOIN media_items mi ON mi.file_id = mf.id
             WHERE ps.user_id = ? AND ps.completed = 0
               AND ps.position > 0
               AND (mf.duration IS NULL OR ps.position < mf.duration)",
        )
        .bind(user_id as i64)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить продолжение (фильмы)")?;

        // Эпизоды: по одной карточке на сериал — последний просмотренный эпизод,
        // а если он досмотрен, то следующий за ним (по сезону и номеру).
        let episode_rows = sqlx::query(
            "WITH last AS (
                SELECT e.id, e.series_id, e.season_number, e.episode_number, ps.position, ps.last_watched,
                       (ps.completed = 1 OR (mf.duration IS NOT NULL AND ps.position >= mf.duration)) AS finished,
                       ROW_NUMBER() OVER (PARTITION BY e.series_id ORDER BY ps.last_watched DESC) AS rn
                FROM playback_state ps
                JOIN media_files mf ON mf.id = ps.file_id
                JOIN episodes e ON e.file_id = mf.id
                WHERE ps.user_id = ?
             ),
             target AS (
                SELECT CASE WHEN l.finished THEN (
                           SELECT n.id FROM episodes n
                           WHERE n.series_id = l.series_id
                             AND (n.season_number > l.season_number
                                  OR (n.season_number = l.season_number AND n.episode_number > l.episode_number))
                           ORDER BY n.season_number, n.episode_number
                           LIMIT 1
                       ) ELSE l.id END AS episode_id,
                       l.last_watched
                FROM last l
                WHERE l.rn = 1 AND (l.finished OR l.position > 0)
             )
             SELECT e.id, COALESCE(s.custom_title, s.tmdb_title, s.title),
                    CASE WHEN nps.completed = 1 THEN 0 ELSE COALESCE(nps.position, 0) END,
                    mf.duration, t.last_watched,
                    e.series_id, e.season_number, e.episode_number, e.title AS episode_title,
                    s.poster_file, s.backdrop_file
             FROM target t
             JOIN episodes e ON e.id = t.episode_id
             JOIN media_files mf ON mf.id = e.file_id
             JOIN media_items s ON s.id = e.series_id
             LEFT JOIN playback_state nps ON nps.user_id = ? AND nps.file_id = e.file_id",
        )
        .bind(user_id as i64)
        .bind(user_id as i64)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить продолжение (эпизоды)")?;

        let mut items: Vec<ContinueWatchingItem> = Vec::new();

        for row in movie_rows {
            let id = row.get::<String, _>(0);
            items.push(ContinueWatchingItem {
                poster: image_url(&id, row.get::<Option<String>, _>(5).as_deref(), "poster"),
                backdrop: image_url(&id, row.get::<Option<String>, _>(6).as_deref(), "backdrop"),
                id,
                title: row.get::<String, _>(1),
                media_type: MediaType::Movie,
                position: row.get::<i64, _>(2) as u64,
                duration: row.get::<Option<i64>, _>(3).map(|d| d as u64),
                last_watched: parse_created_at(row.get::<Option<String>, _>(4)),
                series_id: None,
                season_number: None,
                episode_number: None,
                episode_title: None,
            });
        }

        for row in episode_rows {
            // Обложка у эпизода — постер сериала, поэтому URL строится по series_id
            let series_id = row.get::<String, _>(5);
            items.push(ContinueWatchingItem {
                poster: image_url(
                    &series_id,
                    row.get::<Option<String>, _>(9).as_deref(),
                    "poster",
                ),
                backdrop: image_url(
                    &series_id,
                    row.get::<Option<String>, _>(10).as_deref(),
                    "backdrop",
                ),
                id: row.get::<String, _>(0),
                title: row.get::<String, _>(1),
                media_type: MediaType::TvSeries,
                position: row.get::<i64, _>(2) as u64,
                duration: row.get::<Option<i64>, _>(3).map(|d| d as u64),
                last_watched: parse_created_at(row.get::<Option<String>, _>(4)),
                series_id: Some(series_id),
                season_number: Some(row.get::<i64, _>(6) as u32),
                episode_number: Some(row.get::<i64, _>(7) as u32),
                episode_title: row.get::<Option<String>, _>(8),
            });
        }

        // Сортировка по времени просмотра (свежие сверху), затем ограничение.
        items.sort_by_key(|b| std::cmp::Reverse(b.last_watched));
        items.truncate(limit.max(0) as usize);

        Ok(items)
    }

    /// Создает нового пользователя
    pub async fn create_user(&self, username: &str, password_hash: &str) -> Result<u64> {
        let result =
            sqlx::query("INSERT INTO users (username, password_hash) VALUES (?, ?) RETURNING id")
                .bind(username)
                .bind(password_hash)
                .fetch_one(&self.pool)
                .await
                .context("Не удалось создать пользователя")?;

        Ok(result.get::<i64, _>(0) as u64)
    }

    /// Получает пользователя по имени
    pub async fn get_user_by_username(&self, username: &str) -> Result<Option<(u64, String)>> {
        let row = sqlx::query("SELECT id, password_hash FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
            .context("Не удалось получить пользователя")?;

        if let Some(row) = row {
            let id = row.get::<i64, _>(0) as u64;
            let password_hash = row.get::<String, _>(1);
            Ok(Some((id, password_hash)))
        } else {
            Ok(None)
        }
    }

    /// Первый зарегистрированный пользователь (id, username) — под ним входят из LAN
    pub async fn get_first_user(&self) -> Result<Option<(u64, String)>> {
        let row = sqlx::query("SELECT id, username FROM users ORDER BY id LIMIT 1")
            .fetch_optional(&self.pool)
            .await
            .context("Не удалось получить пользователя")?;

        Ok(row.map(|row| (row.get::<i64, _>(0) as u64, row.get::<String, _>(1))))
    }

    /// Получает медиа элемент по ID
    pub async fn get_media_item_by_id(&self, id: &str) -> Result<Option<MediaItem>> {
        let row = sqlx::query(&format!(
            "SELECT mi.id, mi.library_id, COALESCE(mi.custom_title, mi.tmdb_title, mi.title), COALESCE(mi.year, mi.tmdb_year), mi.media_type, mi.created_at, {FILE_COLUMNS}, {TMDB_COLUMNS}, mi.custom_title, mi.tmdb_end_year, mi.tmdb_ongoing \
             FROM media_items mi LEFT JOIN media_files mf ON mi.file_id = mf.id WHERE mi.id = ?"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("Не удалось получить медиа элемент")?;

        Ok(row.map(row_to_media_item))
    }

    /// Элементы, для которых ещё не пробовали получить метаданные TMDB на этом языке.
    /// Поиск идёт по ручному названию или имени файла, а не по прошлому переводу.
    /// Статус продолжающихся сериалов перепроверяется раз в неделю при запуске/скане.
    /// Возвращает (id, title, year, media_type).
    pub async fn get_items_pending_tmdb(
        &self,
        limit: i64,
        language: &str,
    ) -> Result<Vec<(String, String, Option<u32>, MediaType)>> {
        let rows = sqlx::query(
            "SELECT id, COALESCE(custom_title, title), year, media_type FROM media_items
             WHERE tmdb_synced_at IS NULL OR tmdb_language IS NOT ?
                OR (tmdb_ongoing = 1 AND tmdb_synced_at < datetime('now', '-7 days'))
             ORDER BY created_at LIMIT ?",
        )
        .bind(language)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить элементы без метаданных TMDB")?;

        Ok(rows
            .into_iter()
            .map(|row| {
                let media_type = match row.get::<String, _>(3).as_str() {
                    "tv" => MediaType::TvSeries,
                    _ => MediaType::Movie,
                };
                (
                    row.get::<String, _>(0),
                    row.get::<String, _>(1),
                    row.get::<Option<i64>, _>(2).map(|y| y as u32),
                    media_type,
                )
            })
            .collect())
    }

    /// Элементы без обложки (`poster_file` или `backdrop_file`; NULL означает, что картинки
    /// нет), которым их можно снять кадром из видео: TMDB их уже отработал (или ключа нет
    /// вовсе — тогда `require_tmdb_synced` выключен). У сериала своего файла нет, для кадра
    /// берётся файл первого эпизода. Возвращает (id, file_path, duration в секундах).
    pub async fn get_items_needing_poster_frame(
        &self,
        require_tmdb_synced: bool,
    ) -> Result<Vec<(String, PathBuf, Option<u64>)>> {
        let synced_filter = if require_tmdb_synced {
            "AND mi.tmdb_synced_at IS NOT NULL"
        } else {
            ""
        };
        let rows = sqlx::query(&format!(
            "SELECT mi.id, mf.file_path, mf.duration
             FROM media_items mi
             JOIN media_files mf ON mf.id = COALESCE(
                 mi.file_id,
                 (SELECT e.file_id FROM episodes e
                  WHERE e.series_id = mi.id
                  ORDER BY e.season_number, e.episode_number LIMIT 1)
             )
             WHERE (mi.poster_file IS NULL OR mi.backdrop_file IS NULL) {synced_filter}"
        ))
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить элементы без обложки")?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = row.get::<String, _>(0);
                let file_path = PathBuf::from(row.get::<String, _>(1));
                let duration = row.get::<Option<i64>, _>(2).map(|d| d as u64);
                Some((id, file_path, duration))
            })
            .collect())
    }

    /// Файлы, у которых `field_order` ещё не определён. NULL здесь означает «не пробовали»,
    /// а не «прогрессивный»: ffprobe для прогрессива возвращает "progressive", и это значение
    /// мы и пишем — иначе бэкфилл гонял бы ffprobe по одним и тем же файлам каждый старт.
    pub async fn get_files_pending_field_order(&self, limit: i64) -> Result<Vec<(u64, PathBuf)>> {
        let rows = sqlx::query(
            "SELECT id, file_path FROM media_files
             WHERE field_order IS NULL
             ORDER BY id LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить файлы без field_order")?;

        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get::<i64, _>(0) as u64,
                    PathBuf::from(row.get::<String, _>(1)),
                )
            })
            .collect())
    }

    /// Файлы, у которых список аудиодорожек ещё не читали. Пустой массив (`"[]"`) —
    /// это «пробовали, дорожек не нашли», такие файлы очередь больше не выбирает.
    pub async fn get_files_pending_audio_tracks(&self, limit: i64) -> Result<Vec<(u64, PathBuf)>> {
        let rows = sqlx::query(
            "SELECT id, file_path FROM media_files
             WHERE audio_tracks IS NULL
             ORDER BY id LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить файлы без audio_tracks")?;

        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get::<i64, _>(0) as u64,
                    PathBuf::from(row.get::<String, _>(1)),
                )
            })
            .collect())
    }

    /// Кандидат prewarm-очереди карт сегментов (см. [`PrewarmCandidate`]).
    /// Очередь prewarm: файлы с положительной длительностью, у которых ещё нет **никакой**
    /// строки карты сегментов (задача 3). `duration > 0` отсекает файлы с `duration = 0`
    /// (короче секунды / битый контейнер): `build_segment_map` бейлится на `duration > 0.0`
    /// до grid-early-return, строки нет и ошибок записи нет — файл был бы вечным в очереди.
    /// `NOT EXISTS` **любой** строки (не per-profile): файл с картой под любым ключом
    /// (в т.ч. fallback-строкой) выпадает из выборки — голодания головы очереди нет.
    pub async fn get_prewarm_candidates(&self, limit: i64) -> Result<Vec<PrewarmCandidate>> {
        let rows = sqlx::query(
            "SELECT id, file_path, duration, created_at, video_codec, pix_fmt, field_order,
                    audio_codec, audio_tracks
             FROM media_files
             WHERE duration IS NOT NULL AND duration > 0
               AND NOT EXISTS (
                   SELECT 1 FROM media_file_segments s WHERE s.file_id = media_files.id
               )
             ORDER BY id LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить очередь prewarm карт сегментов")?;

        Ok(rows
            .into_iter()
            .map(|row| PrewarmCandidate {
                id: row.get::<i64, _>(0) as u64,
                file_path: PathBuf::from(row.get::<String, _>(1)),
                duration: row.get::<Option<i64>, _>(2).map(|d| d as u64),
                created_at: parse_created_at(row.get::<Option<String>, _>(3))
                    .unwrap_or_else(chrono::Utc::now),
                video_codec: row.get::<Option<String>, _>(4),
                pix_fmt: row.get::<Option<String>, _>(5),
                field_order: row.get::<Option<String>, _>(6),
                audio_codec: row.get::<Option<String>, _>(7),
                audio_tracks: audio_tracks_from_json(row.get::<Option<String>, _>(8)),
            })
            .collect())
    }

    /// Проставляет список аудиодорожек. Карты сегментов сбрасывать не нужно: от дорожки
    /// они не зависят (см. docs/decisions/0007).
    pub async fn set_audio_tracks(&self, file_id: u64, tracks: &[AudioTrack]) -> Result<()> {
        sqlx::query("UPDATE media_files SET audio_tracks = ? WHERE id = ?")
            .bind(serde_json::to_string(tracks).unwrap_or_else(|_| "[]".to_string()))
            .bind(file_id as i64)
            .execute(&self.pool)
            .await
            .context("Не удалось сохранить audio_tracks")?;

        Ok(())
    }

    /// Проставляет `field_order` и сбрасывает кэш карт сегментов этого файла: если файл
    /// оказался чересстрочным, его профиль меняется с copy на перекодирование, и старая
    /// карта профилю больше не подходит.
    pub async fn set_field_order(&self, file_id: u64, field_order: &str) -> Result<()> {
        sqlx::query("UPDATE media_files SET field_order = ? WHERE id = ?")
            .bind(field_order)
            .bind(file_id as i64)
            .execute(&self.pool)
            .await
            .context("Не удалось сохранить field_order")?;

        sqlx::query("DELETE FROM media_file_segments WHERE file_id = ?")
            .bind(file_id as i64)
            .execute(&self.pool)
            .await
            .context("Не удалось сбросить карты сегментов")?;

        Ok(())
    }

    /// Сохраняет метаданные TMDB и отмечает элемент как синхронизированный
    pub async fn update_tmdb_metadata(
        &self,
        id: &str,
        found: &TmdbMatch,
        language: &str,
        poster_file: Option<&str>,
        backdrop_file: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE media_items
             SET tmdb_id = ?, tmdb_title = ?, tmdb_year = ?, tmdb_end_year = ?, tmdb_ongoing = ?,
                 tmdb_language = ?, overview = ?, rating = ?,
                 poster_file = COALESCE(?, poster_file),
                 backdrop_file = COALESCE(?, backdrop_file),
                 tmdb_synced_at = CURRENT_TIMESTAMP
             WHERE id = ?",
        )
        .bind(found.tmdb_id as i64)
        .bind(found.title.as_deref().filter(|t| !t.trim().is_empty()))
        .bind(found.year.map(i64::from))
        .bind(found.end_year.map(i64::from))
        .bind(found.ongoing)
        .bind(language)
        .bind(found.overview.as_deref())
        .bind(found.rating)
        .bind(poster_file)
        .bind(backdrop_file)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("Не удалось сохранить метаданные TMDB")?;

        Ok(())
    }

    /// Отмечает попытку синхронизации без результата, чтобы не долбить API
    /// одним и тем же ненайденным названием на каждом скане
    pub async fn mark_tmdb_synced(&self, id: &str, language: &str) -> Result<()> {
        sqlx::query("UPDATE media_items SET tmdb_synced_at = CURRENT_TIMESTAMP, tmdb_language = ?, tmdb_title = NULL, tmdb_year = NULL, tmdb_end_year = NULL, tmdb_ongoing = NULL WHERE id = ?")
            .bind(language)
            .bind(id)
            .execute(&self.pool)
            .await
            .context("Не удалось отметить синхронизацию TMDB")?;

        Ok(())
    }

    /// Имя закэшированного файла обложки (`kind` — "poster" или "backdrop")
    pub async fn get_image_file(&self, id: &str, kind: &str) -> Result<Option<String>> {
        let column = match kind {
            "poster" => "poster_file",
            "backdrop" => "backdrop_file",
            _ => return Ok(None),
        };

        let row = sqlx::query(&format!("SELECT {column} FROM media_items WHERE id = ?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .context("Не удалось получить файл обложки")?;

        Ok(row.and_then(|r| r.get::<Option<String>, _>(0)))
    }

    /// Записывает файл обложки элементу (`kind` — "poster" или "backdrop"). `false`, если
    /// поле уже было заполнено: параллельный проход TMDB мог поставить настоящую картинку
    /// раньше — тогда кадр не нужен.
    pub async fn set_image_file(&self, id: &str, kind: &str, file: &str) -> Result<bool> {
        let column = match kind {
            "poster" => "poster_file",
            "backdrop" => "backdrop_file",
            _ => anyhow::bail!("Неизвестный тип обложки: {kind}"),
        };
        let result = sqlx::query(&format!(
            "UPDATE media_items SET {column} = ? WHERE id = ? AND {column} IS NULL"
        ))
        .bind(file)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("Не удалось записать файл обложки")?;

        Ok(result.rows_affected() > 0)
    }

    /// Задаёт (или снимает, если `None`) пользовательское название.
    /// Сбрасывает `tmdb_synced_at`: фоновое обогащение перезапросит TMDB по новому названию.
    /// Возвращает false, если элемента нет.
    pub async fn set_custom_title(&self, id: &str, custom_title: Option<&str>) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE media_items SET custom_title = ?, tmdb_synced_at = NULL WHERE id = ?",
        )
        .bind(custom_title)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("Не удалось сохранить пользовательское название")?;

        Ok(result.rows_affected() > 0)
    }

    /// Номера сезонов, для которых у сериала есть эпизоды
    pub async fn get_season_numbers(&self, series_id: &str) -> Result<Vec<u32>> {
        let rows = sqlx::query(
            "SELECT DISTINCT season_number FROM episodes WHERE series_id = ? ORDER BY season_number",
        )
        .bind(series_id)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить сезоны сериала")?;

        Ok(rows
            .into_iter()
            .map(|r| r.get::<i64, _>(0) as u32)
            .collect())
    }

    /// Сохраняет постер сезона
    pub async fn upsert_season_image(
        &self,
        series_id: &str,
        season_number: u32,
        poster_file: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO season_images (series_id, season_number, poster_file)
             VALUES (?, ?, ?)
             ON CONFLICT(series_id, season_number)
             DO UPDATE SET poster_file = excluded.poster_file",
        )
        .bind(series_id)
        .bind(season_number as i64)
        .bind(poster_file)
        .execute(&self.pool)
        .await
        .context("Не удалось сохранить постер сезона")?;

        Ok(())
    }

    /// Имя закэшированного файла постера сезона
    pub async fn get_season_image_file(
        &self,
        series_id: &str,
        season_number: u32,
    ) -> Result<Option<String>> {
        let row = sqlx::query(
            "SELECT poster_file FROM season_images WHERE series_id = ? AND season_number = ?",
        )
        .bind(series_id)
        .bind(season_number as i64)
        .fetch_optional(&self.pool)
        .await
        .context("Не удалось получить постер сезона")?;

        Ok(row.and_then(|r| r.get::<Option<String>, _>(0)))
    }

    /// URL постеров сезонов сериала, по номеру сезона
    pub async fn get_season_posters(&self, series_id: &str) -> Result<Vec<(u32, String)>> {
        let rows = sqlx::query(
            "SELECT season_number, poster_file FROM season_images
             WHERE series_id = ? AND poster_file IS NOT NULL",
        )
        .bind(series_id)
        .fetch_all(&self.pool)
        .await
        .context("Не удалось получить постеры сезонов")?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let season = r.get::<i64, _>(0) as u32;
                let file = r.get::<String, _>(1);
                (
                    season,
                    format!("/api/series/{series_id}/seasons/{season}/poster?v={file}"),
                )
            })
            .collect())
    }

    /// Удаляет постеры сезонов сериала, возвращая имена файлов для чистки кэша
    pub async fn clear_season_images(&self, series_id: &str) -> Result<Vec<String>> {
        let rows =
            sqlx::query("DELETE FROM season_images WHERE series_id = ? RETURNING poster_file")
                .bind(series_id)
                .fetch_all(&self.pool)
                .await
                .context("Не удалось удалить постеры сезонов")?;

        Ok(rows
            .into_iter()
            .filter_map(|r| r.get::<Option<String>, _>(0))
            .collect())
    }

    /// Сбрасывает отметки синхронизации — следующий проход перезапросит TMDB
    pub async fn reset_tmdb_sync(&self) -> Result<u64> {
        let result = sqlx::query("UPDATE media_items SET tmdb_synced_at = NULL")
            .execute(&self.pool)
            .await
            .context("Не удалось сбросить синхронизацию TMDB")?;

        Ok(result.rows_affected())
    }
}

/// Генерирует новый идентификатор сущности (UUID v7, отсортирован по времени).
fn new_entity_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn media_type_str(media_type: &MediaType) -> &'static str {
    match media_type {
        MediaType::Movie => "movie",
        MediaType::TvSeries => "tv",
    }
}

// SQLite CURRENT_TIMESTAMP пишет "YYYY-MM-DD HH:MM:SS" в UTC, без зоны — это не RFC 3339
fn parse_created_at(s: Option<String>) -> Option<DateTime<Utc>> {
    let s = s?;
    DateTime::parse_from_rfc3339(&s)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|dt| dt.and_utc())
        })
}

fn row_to_media_file(row: sqlx::sqlite::SqliteRow) -> MediaFile {
    MediaFile {
        id: row.get::<i64, _>(0) as u64,
        file_path: PathBuf::from(row.get::<String, _>(1)),
        duration: row.get::<Option<i64>, _>(2).map(|d| d as u64),
        resolution: row.get::<Option<String>, _>(3),
        video_codec: row.get::<Option<String>, _>(4),
        audio_codec: row.get::<Option<String>, _>(5),
        video_bitrate: row.get::<Option<i64>, _>(6).map(|b| b as u64),
        pix_fmt: row.get::<Option<String>, _>(7),
        field_order: row.get::<Option<String>, _>(8),
        audio_tracks: audio_tracks_from_json(row.get::<Option<String>, _>(9)),
    }
}

/// Дорожки хранятся одной JSON-колонкой: их читают только целиком, для выбора в плеере,
/// и по ним никогда не ищут — отдельная таблица не окупается.
/// Пустой список пишется как `"[]"`, а не NULL: NULL означает «дорожки ещё не читали»
/// и служит очередью бэкфилла — файл без звука не должен попадать в неё каждый старт.
fn audio_tracks_to_json(tracks: &[AudioTrack]) -> Option<String> {
    Some(serde_json::to_string(tracks).unwrap_or_else(|_| "[]".to_string()))
}

/// Битый или отсутствующий JSON — пустой список: сервер трактует его как «одна дорожка 0».
fn audio_tracks_from_json(json: Option<String>) -> Vec<AudioTrack> {
    json.and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

/// Общая часть SELECT'а для полей файла — порядок колонок фиксирован и разбирается
/// в `row_to_file_info` начиная с `offset`.
const FILE_COLUMNS: &str = "mf.id, mf.file_path, mf.duration, mf.resolution, \
                            mf.video_codec, mf.audio_codec, mf.video_bitrate, mf.pix_fmt, \
                            mf.field_order, mf.audio_tracks";

/// Колонки метаданных TMDB — идут в SELECT'ах сразу после `FILE_COLUMNS`
/// и разбираются в `row_to_tmdb_info`.
const TMDB_COLUMNS: &str = "mi.tmdb_id, mi.overview, mi.rating, mi.poster_file, mi.backdrop_file";

/// Строит URL картинки на этом сервере; None, если файл не закэширован.
/// `?v=` — имя закэшированного файла: оно меняется вместе с картинкой, иначе
/// клиент неделю показывал бы старую обложку из своего кэша.
fn image_url(media_id: &str, file: Option<&str>, kind: &str) -> Option<String> {
    file.map(|file| format!("/api/media/{media_id}/{kind}?v={file}"))
}

/// Разбирает 5 колонок TMDB (`TMDB_COLUMNS`), начиная с `offset`.
fn row_to_tmdb_info(row: &sqlx::sqlite::SqliteRow, offset: usize, media_id: &str) -> TmdbInfo {
    TmdbInfo {
        tmdb_id: row.get::<Option<i64>, _>(offset).map(|id| id as u64),
        overview: row.get::<Option<String>, _>(offset + 1),
        rating: row.get::<Option<f64>, _>(offset + 2),
        poster: image_url(
            media_id,
            row.get::<Option<String>, _>(offset + 3).as_deref(),
            "poster",
        ),
        backdrop: image_url(
            media_id,
            row.get::<Option<String>, _>(offset + 4).as_deref(),
            "backdrop",
        ),
    }
}

/// Разбирает 10 колонок файла (`FILE_COLUMNS`), начиная с `offset`.
/// Колонка `mf.id` (по смещению `offset`) не нужна наружу и пропускается.
fn row_to_file_info(row: &sqlx::sqlite::SqliteRow, offset: usize) -> MediaFileInfo {
    MediaFileInfo {
        file_path: row
            .get::<Option<String>, _>(offset + 1)
            .map(PathBuf::from)
            .unwrap_or_default(),
        duration: row.get::<Option<i64>, _>(offset + 2).map(|d| d as u64),
        resolution: row.get::<Option<String>, _>(offset + 3),
        video_codec: row.get::<Option<String>, _>(offset + 4),
        audio_codec: row.get::<Option<String>, _>(offset + 5),
        video_bitrate: row.get::<Option<i64>, _>(offset + 6).map(|b| b as u64),
        pix_fmt: row.get::<Option<String>, _>(offset + 7),
        field_order: row.get::<Option<String>, _>(offset + 8),
        audio_tracks: audio_tracks_from_json(row.get::<Option<String>, _>(offset + 9)),
    }
}

/// Ожидает колонки: id, library_id, title, year, media_type, created_at,
/// затем `FILE_COLUMNS` (10 колонок), `TMDB_COLUMNS` (5 колонок), custom_title и годы сериала
fn row_to_media_item(row: sqlx::sqlite::SqliteRow) -> MediaItem {
    let media_type = match row.get::<String, _>(4).as_str() {
        "tv" => MediaType::TvSeries,
        _ => MediaType::Movie,
    };
    let id = row.get::<String, _>(0);

    MediaItem {
        tmdb: row_to_tmdb_info(&row, 16, &id),
        id,
        library_id: row.get::<Option<i64>, _>(1).map(|id| id as u64),
        title: row.get::<String, _>(2),
        custom_title: row.get::<Option<String>, _>(21),
        year: row.get::<Option<i64>, _>(3).map(|y| y as u32),
        end_year: row.get::<Option<i64>, _>("tmdb_end_year").map(|y| y as u32),
        ongoing: row.get("tmdb_ongoing"),
        media_type,
        created_at: parse_created_at(row.get::<Option<String>, _>(5)),
        file: row_to_file_info(&row, 6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Создаёт БД в памяти со схемой из миграции.
    async fn test_db() -> Database {
        let pool = SqlitePoolOptions::new()
            .max_connections(1) // in-memory БД живёт в рамках одного соединения
            .connect("sqlite::memory:")
            .await
            .unwrap();

        sqlx::raw_sql(include_str!("../migrations/001_initial_schema.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/002_add_pix_fmt.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/003_tmdb_metadata.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/004_segment_index.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/006_custom_title.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/007_season_posters.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/008_add_field_order.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/009_audio_tracks.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/010_tmdb_titles.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/011_tmdb_year.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/012_series_year_range.sql"))
            .execute(&pool)
            .await
            .unwrap();

        Database { pool }
    }

    async fn insert_file(db: &Database, path: &str) -> u64 {
        db.insert_media_file(&MediaFile {
            id: 0,
            file_path: PathBuf::from(path),
            duration: Some(100),
            resolution: None,
            video_codec: None,
            audio_codec: None,
            video_bitrate: None,
            pix_fmt: None,
            field_order: None,
            audio_tracks: Vec::new(),
        })
        .await
        .unwrap()
    }

    fn tmdb_match(media_type: MediaType, title: Option<&str>) -> TmdbMatch {
        TmdbMatch {
            tmdb_id: 808,
            media_type,
            title: title.map(str::to_string),
            year: None,
            end_year: None,
            ongoing: None,
            overview: None,
            rating: None,
            poster_path: None,
            backdrop_path: None,
        }
    }

    #[tokio::test]
    async fn tmdb_year_is_a_fallback_and_survives_rescanning() {
        let db = test_db().await;
        for media_type in [MediaType::Movie, MediaType::TvSeries] {
            for source_year in [None, Some(2000)] {
                let path = PathBuf::from(format!("/media/{media_type:?}-{source_year:?}.mkv"));
                let file = insert_file(&db, path.to_str().unwrap()).await;
                let item = db
                    .insert_media_item(
                        None,
                        "Shrek",
                        source_year,
                        &media_type,
                        (media_type == MediaType::Movie).then_some(file),
                    )
                    .await
                    .unwrap();
                let mut found = tmdb_match(media_type.clone(), Some("Шрек"));
                found.year = Some(2001);
                db.update_tmdb_metadata(&item, &found, "ru-RU", None, None)
                    .await
                    .unwrap();

                let expected = source_year.or(Some(2001));
                assert_eq!(
                    db.get_media_item_by_id(&item).await.unwrap().unwrap().year,
                    expected
                );
                let library = db.get_media_items(Some(&media_type)).await.unwrap();
                assert_eq!(
                    library.iter().find(|m| m.id == item).unwrap().year,
                    expected
                );

                // Для следующего поиска используем только год из имени файла.
                let pending = db.get_items_pending_tmdb(50, "en-US").await.unwrap();
                assert_eq!(pending.iter().find(|p| p.0 == item).unwrap().2, source_year);

                if media_type == MediaType::Movie {
                    assert!(
                        !db.refresh_movie_title(&path, "Shrek", source_year)
                            .await
                            .unwrap()
                    );
                    assert!(
                        db.get_items_pending_tmdb(50, "ru-RU")
                            .await
                            .unwrap()
                            .is_empty()
                    );
                    assert_eq!(
                        db.get_media_item_by_id(&item).await.unwrap().unwrap().year,
                        expected
                    );

                    // Новый год из имени файла немедленно получает приоритет.
                    assert!(
                        db.refresh_movie_title(&path, "Shrek", Some(2002))
                            .await
                            .unwrap()
                    );
                    assert_eq!(
                        db.get_media_item_by_id(&item).await.unwrap().unwrap().year,
                        Some(2002)
                    );
                    db.refresh_movie_title(&path, "Shrek", source_year)
                        .await
                        .unwrap();
                }

                // Если новый ответ не содержит даты, старый год TMDB не остаётся.
                found.year = None;
                db.update_tmdb_metadata(&item, &found, "ru-RU", None, None)
                    .await
                    .unwrap();
                assert_eq!(
                    db.get_media_item_by_id(&item).await.unwrap().unwrap().year,
                    source_year
                );

                found.year = Some(2001);
                db.update_tmdb_metadata(&item, &found, "ru-RU", None, None)
                    .await
                    .unwrap();
                db.mark_tmdb_synced(&item, "en-US").await.unwrap();
                assert_eq!(
                    db.get_media_item_by_id(&item).await.unwrap().unwrap().year,
                    source_year
                );
                // Не оставляем записи из прошлых итераций в очереди ru-RU.
                db.mark_tmdb_synced(&item, "ru-RU").await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn tmdb_year_migration_requeues_only_matches_without_source_year() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for migration in sqlx::migrate!("./migrations")
            .iter()
            .filter(|m| m.version < 11)
        {
            sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
        }
        let db = Database { pool };
        let mut items = Vec::new();
        for (year, matched) in [(None, true), (Some(2000), true), (None, false)] {
            let item = db
                .insert_media_item(None, "Shrek", year, &MediaType::Movie, None)
                .await
                .unwrap();
            sqlx::query("UPDATE media_items SET tmdb_id = ?, tmdb_language = 'ru-RU', tmdb_synced_at = CURRENT_TIMESTAMP WHERE id = ?")
                .bind(matched.then_some(808_i64))
                .bind(&item)
                .execute(&db.pool).await.unwrap();
            items.push(item);
        }
        sqlx::raw_sql(include_str!("../migrations/011_tmdb_year.sql"))
            .execute(&db.pool)
            .await
            .unwrap();
        let pending: Vec<String> =
            sqlx::query_scalar("SELECT id FROM media_items WHERE tmdb_synced_at IS NULL")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0], items[0]);
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>("SELECT year FROM media_items WHERE id = ?")
                .bind(&items[1])
                .fetch_one(&db.pool)
                .await
                .unwrap(),
            Some(2000_i64)
        );
    }

    #[tokio::test]
    async fn series_year_ranges_reach_library_and_details_and_refresh_after_a_week() {
        let db = test_db().await;
        let series = db
            .insert_media_item(None, "Breaking Bad", None, &MediaType::TvSeries, None)
            .await
            .unwrap();
        let mut found = tmdb_match(MediaType::TvSeries, Some("Во все тяжкие"));
        found.year = Some(2008);
        found.ongoing = Some(true);
        db.update_tmdb_metadata(&series, &found, "ru-RU", None, None)
            .await
            .unwrap();
        assert!(
            db.get_items_pending_tmdb(50, "ru-RU")
                .await
                .unwrap()
                .is_empty()
        );

        sqlx::query(
            "UPDATE media_items SET tmdb_synced_at = datetime('now', '-8 days') WHERE id = ?",
        )
        .bind(&series)
        .execute(&db.pool)
        .await
        .unwrap();
        let pending = db.get_items_pending_tmdb(50, "ru-RU").await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, series);

        found.ongoing = Some(false);
        found.end_year = Some(2013);
        db.update_tmdb_metadata(&series, &found, "ru-RU", None, None)
            .await
            .unwrap();
        let detail = db.get_media_item_by_id(&series).await.unwrap().unwrap();
        assert_eq!(
            (detail.year, detail.end_year, detail.ongoing),
            (Some(2008), Some(2013), Some(false))
        );
        let library = db.get_media_items(None).await.unwrap();
        assert_eq!(
            (library[0].year, library[0].end_year, library[0].ongoing),
            (Some(2008), Some(2013), Some(false))
        );
        let json = serde_json::to_value(&detail).unwrap();
        assert_eq!(json["end_year"], 2013);
        assert_eq!(json["ongoing"], false);
        sqlx::query(
            "UPDATE media_items SET tmdb_synced_at = datetime('now', '-8 days') WHERE id = ?",
        )
        .bind(&series)
        .execute(&db.pool)
        .await
        .unwrap();
        assert!(
            db.get_items_pending_tmdb(50, "ru-RU")
                .await
                .unwrap()
                .is_empty()
        );

        // После нового поиска без результата старый диапазон не остаётся.
        db.mark_tmdb_synced(&series, "en-US").await.unwrap();
        let detail = db.get_media_item_by_id(&series).await.unwrap().unwrap();
        assert_eq!(
            (detail.year, detail.end_year, detail.ongoing),
            (None, None, None)
        );
    }

    #[tokio::test]
    async fn series_year_range_migration_requeues_existing_series() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for migration in sqlx::migrate!("./migrations")
            .iter()
            .filter(|m| m.version < 12)
        {
            sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
        }
        let db = Database { pool };
        let mut series_id = String::new();
        for (media_type, matched) in [
            (MediaType::TvSeries, true),
            (MediaType::Movie, true),
            (MediaType::TvSeries, false),
        ] {
            let item = db
                .insert_media_item(None, "Title", Some(2008), &media_type, None)
                .await
                .unwrap();
            sqlx::query("UPDATE media_items SET tmdb_id = ?, tmdb_language = 'ru-RU', tmdb_synced_at = CURRENT_TIMESTAMP WHERE id = ?")
                .bind(matched.then_some(1396_i64)).bind(&item).execute(&db.pool).await.unwrap();
            if matched && media_type == MediaType::TvSeries {
                series_id = item;
            }
        }
        sqlx::raw_sql(include_str!("../migrations/012_series_year_range.sql"))
            .execute(&db.pool)
            .await
            .unwrap();
        let pending = db.get_items_pending_tmdb(50, "ru-RU").await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, series_id);
    }

    #[tokio::test]
    async fn localized_titles_reach_library_details_and_continue_watching() {
        let db = test_db().await;
        let user = db.create_user("viewer", "hash").await.unwrap();
        for media_type in [MediaType::Movie, MediaType::TvSeries] {
            let file = insert_file(&db, &format!("/media/{media_type:?}.mkv")).await;
            let item = db
                .insert_media_item(
                    None,
                    "Shrek",
                    Some(2001),
                    &media_type,
                    (media_type == MediaType::Movie).then_some(file),
                )
                .await
                .unwrap();
            if media_type == MediaType::TvSeries {
                db.insert_episode(&item, 1, 1, None, file).await.unwrap();
            }
            db.upsert_playback_state(user, file, 20, false, None)
                .await
                .unwrap();

            let found = tmdb_match(media_type.clone(), Some("Шрек"));
            db.update_tmdb_metadata(&item, &found, "ru-RU", None, None)
                .await
                .unwrap();
            assert_eq!(
                db.get_media_item_by_id(&item).await.unwrap().unwrap().title,
                "Шрек"
            );
            assert_eq!(
                db.get_media_items(Some(&media_type)).await.unwrap()[0].title,
                "Шрек"
            );
            let continuing = db.get_continue_watching(user, 10).await.unwrap();
            assert!(
                continuing
                    .iter()
                    .any(|c| c.title == "Шрек" && c.media_type == media_type)
            );

            // Сканер и поиск продолжают работать по исходному названию.
            let source: String = sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
                .bind(&item)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            assert_eq!(source, "Shrek");
            let pending = db.get_items_pending_tmdb(50, "en-US").await.unwrap();
            assert_eq!(pending.iter().find(|p| p.0 == item).unwrap().1, "Shrek");
            if media_type == MediaType::TvSeries {
                assert_eq!(
                    db.find_series_by_title(None, "Shrek").await.unwrap(),
                    Some(item.clone())
                );
            }

            // Пользовательское название имеет приоритет над переводом TMDB
            // во всех списках: библиотека, детали и «Продолжить просмотр».
            db.set_custom_title(&item, Some("Моё название"))
                .await
                .unwrap();
            db.update_tmdb_metadata(&item, &found, "ru-RU", None, None)
                .await
                .unwrap();
            assert_eq!(
                db.get_media_item_by_id(&item).await.unwrap().unwrap().title,
                "Моё название"
            );
            assert_eq!(
                db.get_media_items(Some(&media_type)).await.unwrap()[0].title,
                "Моё название"
            );
            let continuing = db.get_continue_watching(user, 10).await.unwrap();
            assert!(
                continuing
                    .iter()
                    .any(|c| c.title == "Моё название" && c.media_type == media_type)
            );
            // Убрано пользовательское название — показывается TMDB-название.
            db.set_custom_title(&item, None).await.unwrap();
            assert_eq!(
                db.get_media_item_by_id(&item).await.unwrap().unwrap().title,
                "Шрек"
            );
            // Без совпадения в TMDB пользовательское название показывается.
            db.mark_tmdb_synced(&item, "ru-RU").await.unwrap();
            db.set_custom_title(&item, Some("Моё название"))
                .await
                .unwrap();
            assert_eq!(
                db.get_media_item_by_id(&item).await.unwrap().unwrap().title,
                "Моё название"
            );
            db.set_custom_title(&item, None).await.unwrap();
            assert_eq!(
                db.get_media_item_by_id(&item).await.unwrap().unwrap().title,
                "Shrek"
            );

            // Пустой перевод не скрывает исходное название.
            let untranslated = tmdb_match(media_type, Some("  "));
            db.update_tmdb_metadata(&item, &untranslated, "en-US", None, None)
                .await
                .unwrap();
            assert_eq!(
                db.get_media_item_by_id(&item).await.unwrap().unwrap().title,
                "Shrek"
            );
        }
    }

    #[tokio::test]
    async fn tmdb_language_change_requeues_successful_and_unmatched_items() {
        let db = test_db().await;
        let movie = db
            .insert_media_item(None, "Shrek", Some(2001), &MediaType::Movie, None)
            .await
            .unwrap();
        // Старая БД: синхронизация была, но язык и перевод ещё не сохранялись.
        sqlx::query("UPDATE media_items SET tmdb_synced_at = CURRENT_TIMESTAMP WHERE id = ?")
            .bind(&movie)
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            db.get_items_pending_tmdb(50, "ru-RU").await.unwrap().len(),
            1
        );

        db.update_tmdb_metadata(
            &movie,
            &tmdb_match(MediaType::Movie, Some("Шрек")),
            "ru-RU",
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            db.get_items_pending_tmdb(50, "ru-RU")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.get_items_pending_tmdb(50, "en-US").await.unwrap().len(),
            1
        );

        db.mark_tmdb_synced(&movie, "en-US").await.unwrap();
        assert!(
            db.get_items_pending_tmdb(50, "en-US")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.get_media_item_by_id(&movie)
                .await
                .unwrap()
                .unwrap()
                .title,
            "Shrek"
        );
        assert_eq!(
            db.get_items_pending_tmdb(50, "ru-RU").await.unwrap().len(),
            1
        );
        db.reset_tmdb_sync().await.unwrap();
        assert_eq!(
            db.get_items_pending_tmdb(50, "en-US").await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn rescanning_clears_misparsed_year_and_preserves_custom_title() {
        let db = test_db().await;
        let path = PathBuf::from("/media/Blade Runner 2049.mkv");
        let file = insert_file(&db, path.to_str().unwrap()).await;
        let movie = db
            .insert_media_item(
                None,
                "Blade Runner",
                Some(2049),
                &MediaType::Movie,
                Some(file),
            )
            .await
            .unwrap();
        db.set_custom_title(&movie, Some("Бегущий по лезвию 2049"))
            .await
            .unwrap();
        sqlx::query("UPDATE media_items SET tmdb_synced_at = CURRENT_TIMESTAMP WHERE id = ?")
            .bind(&movie)
            .execute(&db.pool)
            .await
            .unwrap();

        assert!(
            db.refresh_movie_title(&path, "Blade Runner 2049", None)
                .await
                .unwrap()
        );
        let row = sqlx::query(
            "SELECT title, year, custom_title, tmdb_synced_at FROM media_items WHERE id = ?",
        )
        .bind(&movie)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("title"), "Blade Runner 2049");
        assert_eq!(row.get::<Option<i64>, _>("year"), None);
        assert_eq!(
            row.get::<String, _>("custom_title"),
            "Бегущий по лезвию 2049"
        );
        assert_eq!(row.get::<Option<String>, _>("tmdb_synced_at"), None);
        assert!(
            !db.refresh_movie_title(&path, "Blade Runner 2049", None)
                .await
                .unwrap()
        );

        // Исправление одного года без смены названия тоже применяется ровно один раз.
        assert!(
            db.refresh_movie_title(&path, "Blade Runner 2049", Some(2017))
                .await
                .unwrap()
        );
        assert!(
            !db.refresh_movie_title(&path, "Blade Runner 2049", Some(2017))
                .await
                .unwrap()
        );
        assert!(
            db.refresh_movie_title(&path, "Blade Runner 2049", None)
                .await
                .unwrap()
        );
        assert!(
            !db.refresh_movie_title(&path, "Blade Runner 2049", None)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn series_playback_requires_every_episode_for_current_user() {
        let db = test_db().await;
        let user = db.create_user("viewer", "hash").await.unwrap();
        let other = db.create_user("other", "hash").await.unwrap();
        let series = db
            .insert_media_item(None, "Сериал", None, &MediaType::TvSeries, None)
            .await
            .unwrap();
        assert!(
            db.get_series_playback_state(user, &series)
                .await
                .unwrap()
                .is_none()
        );

        let first = insert_file(&db, "/media/s1e1.mp4").await;
        let second = insert_file(&db, "/media/s2e1.mp4").await;
        db.insert_episode(&series, 1, 1, None, first).await.unwrap();
        db.insert_episode(&series, 2, 1, None, second)
            .await
            .unwrap();
        assert!(
            db.get_series_playback_state(user, &series)
                .await
                .unwrap()
                .is_none()
        );

        db.upsert_playback_state(user, first, 0, true, None)
            .await
            .unwrap();
        db.upsert_playback_state(other, second, 100, true, None)
            .await
            .unwrap();
        assert!(
            !db.get_series_playback_state(user, &series)
                .await
                .unwrap()
                .unwrap()
                .completed
        );

        // До хвоста остаётся секунда: сериал ещё не просмотрен.
        db.upsert_playback_state(user, second, 39, false, None)
            .await
            .unwrap();
        assert!(
            !db.get_series_playback_state(user, &series)
                .await
                .unwrap()
                .unwrap()
                .completed
        );
        let now = Utc::now();
        db.upsert_playback_state(user, second, 40, false, Some(now))
            .await
            .unwrap();
        let progress = db
            .get_series_playback_state(user, &series)
            .await
            .unwrap()
            .unwrap();
        assert!(progress.completed);
        assert_eq!(progress.media_id, series);
        assert_eq!(progress.user_id, user);
        assert_eq!(progress.last_watched, Some(now));

        // Новая серия снимает плашку; неизвестная длительность требует completed.
        let third = insert_file(&db, "/media/s2e2.mp4").await;
        db.insert_episode(&series, 2, 2, None, third).await.unwrap();
        assert!(
            !db.get_series_playback_state(user, &series)
                .await
                .unwrap()
                .unwrap()
                .completed
        );
        sqlx::query("UPDATE media_files SET duration = NULL WHERE id = ?")
            .bind(third as i64)
            .execute(&db.pool)
            .await
            .unwrap();
        db.upsert_playback_state(user, third, 100, false, None)
            .await
            .unwrap();
        assert!(
            !db.get_series_playback_state(user, &series)
                .await
                .unwrap()
                .unwrap()
                .completed
        );
        db.upsert_playback_state(user, third, 100, true, None)
            .await
            .unwrap();
        assert!(
            db.get_series_playback_state(user, &series)
                .await
                .unwrap()
                .unwrap()
                .completed
        );
    }

    /// Регрессия: id фильма и эпизода не должны совпадать, иначе стриминг
    /// по /api/media/:id отдавал чужой контент.
    #[tokio::test]
    async fn movie_and_episode_ids_do_not_collide() {
        let db = test_db().await;

        let movie_file = insert_file(&db, "/media/movie.mp4").await;
        let movie_id = db
            .insert_media_item(
                None,
                "Фильм",
                Some(2020),
                &MediaType::Movie,
                Some(movie_file),
            )
            .await
            .unwrap();

        let series_id = db
            .insert_media_item(None, "Сериал", None, &MediaType::TvSeries, None)
            .await
            .unwrap();
        let ep_file = insert_file(&db, "/media/ep.mp4").await;
        let episode_id = db
            .insert_episode(&series_id, 1, 1, None, ep_file)
            .await
            .unwrap();

        assert_ne!(movie_id, episode_id);
        // Все id — валидные UUID.
        for id in [&movie_id, &series_id, &episode_id] {
            assert!(uuid::Uuid::parse_str(id).is_ok(), "не UUID: {id}");
        }
    }

    /// Резолвинг файла по id должен отдавать именно тот файл, что привязан к сущности.
    #[tokio::test]
    async fn resolve_media_file_returns_correct_file() {
        let db = test_db().await;

        let movie_file = insert_file(&db, "/media/movie.mp4").await;
        let movie_id = db
            .insert_media_item(None, "Фильм", None, &MediaType::Movie, Some(movie_file))
            .await
            .unwrap();

        let series_id = db
            .insert_media_item(None, "Сериал", None, &MediaType::TvSeries, None)
            .await
            .unwrap();
        let ep_file = insert_file(&db, "/media/ep.mp4").await;
        let episode_id = db
            .insert_episode(&series_id, 1, 1, None, ep_file)
            .await
            .unwrap();

        let by_movie = db.resolve_media_file(&movie_id).await.unwrap().unwrap();
        assert_eq!(by_movie.file_path, PathBuf::from("/media/movie.mp4"));

        let by_episode = db.resolve_media_file(&episode_id).await.unwrap().unwrap();
        assert_eq!(by_episode.file_path, PathBuf::from("/media/ep.mp4"));

        // id фильма не должен резолвиться как эпизод и наоборот.
        assert!(db.get_episode_by_id(&movie_id).await.unwrap().is_none());
        let ep = db.get_episode_by_id(&episode_id).await.unwrap().unwrap();
        assert_eq!(ep.file.file_path, PathBuf::from("/media/ep.mp4"));
    }

    #[tokio::test]
    async fn segment_map_roundtrip() {
        let db = test_db().await;
        let file_id = insert_file(&db, "/media/movie.mp4").await;

        assert!(db.get_segment_map(file_id, "copy").await.unwrap().is_none());

        db.save_segment_map(file_id, "copy", "[0.0,4.0,8.0]")
            .await
            .unwrap();
        assert_eq!(
            db.get_segment_map(file_id, "copy").await.unwrap().unwrap(),
            "[0.0,4.0,8.0]"
        );

        db.save_segment_map(file_id, "copy", "[0.0,5.0]")
            .await
            .unwrap();
        assert_eq!(
            db.get_segment_map(file_id, "copy").await.unwrap().unwrap(),
            "[0.0,5.0]"
        );
    }

    /// Очередь prewarm (задача 3): в выборку попадают только файлы с положительной
    /// длительностью, у которых нет **никакой** строки в `media_file_segments`.
    /// `NOT EXISTS` — не per-profile: файл с картой под любым ключом (в т.ч. fallback-строкой
    /// `v`) выпадает из выборки, поэтому голодания головы очереди нет.
    #[tokio::test]
    async fn prewarm_queue_selects_only_cold_files_with_positive_duration() {
        let db = test_db().await;

        async fn add(db: &Database, path: &str, duration: Option<u64>) -> u64 {
            db.insert_media_file(&MediaFile {
                id: 0,
                file_path: PathBuf::from(path),
                duration,
                resolution: None,
                video_codec: Some("h264".into()),
                audio_codec: Some("aac".into()),
                video_bitrate: None,
                pix_fmt: Some("yuv420p".into()),
                field_order: None,
                audio_tracks: Vec::new(),
            })
            .await
            .unwrap()
        }

        // Тёплый файл: карта под «copy» — исключён.
        let warm = add(&db, "/media/warm.mp4", Some(100)).await;
        db.save_segment_map(warm, "copy", "[0.0,100.0]")
            .await
            .unwrap();
        // Холодный файл — единственный кандидат.
        let cold = add(&db, "/media/cold.mp4", Some(100)).await;
        // duration NULL и duration = 0 — отсекаются (битый контейнер был бы вечным в очереди).
        let no_duration = add(&db, "/media/null.mp4", None).await;
        let zero_duration = add(&db, "/media/zero.mp4", Some(0)).await;
        // Карта под другим профилем («v», fallback-строка) тоже исключает файл.
        let warm_other_profile = add(&db, "/media/warm_v.mp4", Some(100)).await;
        db.save_segment_map(warm_other_profile, "v", "[0.0,50.0]")
            .await
            .unwrap();

        let candidates = db.get_prewarm_candidates(20).await.unwrap();
        let ids: Vec<u64> = candidates.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            vec![cold],
            "в очереди только холодный файл с положительной длительностью"
        );

        let candidate = &candidates[0];
        assert_eq!(candidate.file_path, PathBuf::from("/media/cold.mp4"));
        assert_eq!(candidate.duration, Some(100));
        assert_eq!(candidate.video_codec.as_deref(), Some("h264"));
        assert_eq!(candidate.pix_fmt.as_deref(), Some("yuv420p"));
        assert_eq!(candidate.audio_codec.as_deref(), Some("aac"));
        // created_at — начало отсчёта метрики времени готовности (задача 6): заполнен,
        // а не подставлен дефолтным now при разборе.
        let epoch_guard = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(
            candidate.created_at > epoch_guard,
            "created_at должен быть разобран из БД, а не подставлен сейчас"
        );
        // Файлы с duration NULL/0 и файлы с любой строкой карты — вне выборки.
        assert!(!ids.contains(&no_duration));
        assert!(!ids.contains(&zero_duration));
        assert!(!ids.contains(&warm));
        assert!(!ids.contains(&warm_other_profile));
    }

    /// Лимит очереди: возвращаются первые `limit` кандидатов в порядке id.
    #[tokio::test]
    async fn prewarm_queue_respects_limit() {
        let db = test_db().await;
        let mut ids = Vec::new();
        for i in 0..3 {
            let id = db
                .insert_media_file(&MediaFile {
                    id: 0,
                    file_path: PathBuf::from(format!("/media/cold{i}.mp4")),
                    duration: Some(100),
                    resolution: None,
                    video_codec: None,
                    audio_codec: None,
                    video_bitrate: None,
                    pix_fmt: None,
                    field_order: None,
                    audio_tracks: Vec::new(),
                })
                .await
                .unwrap();
            ids.push(id);
        }

        let candidates = db.get_prewarm_candidates(2).await.unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].id, ids[0]);
        assert_eq!(candidates[1].id, ids[1]);
    }

    /// Пропавшие с диска файлы удаляются вместе с фильмами и опустевшими сериалами,
    /// файлы вне сканируемой библиотеки — не трогаются.
    #[tokio::test]
    async fn prune_removes_only_missing_files_of_library() {
        let db = test_db().await;

        let kept_file = insert_file(&db, "/media/movies/kept.mp4").await;
        db.insert_media_item(None, "Остался", None, &MediaType::Movie, Some(kept_file))
            .await
            .unwrap();
        let gone_file = insert_file(&db, "/media/movies/gone.mp4").await;
        db.insert_media_item(None, "Пропал", None, &MediaType::Movie, Some(gone_file))
            .await
            .unwrap();
        // Другая библиотека с похожим префиксом — не должна пострадать
        let other_file = insert_file(&db, "/media/movies2/other.mp4").await;
        db.insert_media_item(None, "Чужой", None, &MediaType::Movie, Some(other_file))
            .await
            .unwrap();

        let series_id = db
            .insert_media_item(None, "Сериал", None, &MediaType::TvSeries, None)
            .await
            .unwrap();
        let ep_file = insert_file(&db, "/media/movies/s01e01.mp4").await;
        db.insert_episode(&series_id, 1, 1, None, ep_file)
            .await
            .unwrap();

        let present = std::collections::HashSet::from([PathBuf::from("/media/movies/kept.mp4")]);
        let deleted = db
            .prune_missing_files(std::path::Path::new("/media/movies"), &present)
            .await
            .unwrap();
        assert_eq!(deleted, 2);

        let titles: Vec<String> = db
            .get_media_items(None)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.title)
            .collect();
        assert_eq!(titles, vec!["Остался".to_string(), "Чужой".to_string()]);
        assert!(db.get_episodes(&series_id).await.unwrap().is_empty());
    }
}

/// Ожидает колонки: id, series_id, season_number, episode_number, title, created_at,
/// затем `FILE_COLUMNS`
fn row_to_episode(row: sqlx::sqlite::SqliteRow) -> Episode {
    Episode {
        id: row.get::<String, _>(0),
        series_id: row.get::<String, _>(1),
        season_number: row.get::<i64, _>(2) as u32,
        episode_number: row.get::<i64, _>(3) as u32,
        title: row.get::<Option<String>, _>(4),
        created_at: parse_created_at(row.get::<Option<String>, _>(5)),
        file: row_to_file_info(&row, 6),
    }
}

use crate::config::Config;
use crate::models::MediaType;
use anyhow::{Context, Result};
use chrono::Datelike;
use serde::Deserialize;
use std::path::{Path, PathBuf};

const API_BASE: &str = "https://api.themoviedb.org/3";
const IMAGE_BASE: &str = "https://image.tmdb.org/t/p";
/// Размер постера (2/3, хватает и для деталей на 1080p)
const POSTER_SIZE: &str = "w500";
/// Размер фонового кадра для страницы деталей
const BACKDROP_SIZE: &str = "w1280";
/// Пауза между запросами к API, чтобы не упереться в rate limit при первом скане
const REQUEST_DELAY: std::time::Duration = std::time::Duration::from_millis(120);

/// Найденное на TMDB описание фильма или сериала
#[derive(Debug, Clone)]
pub struct TmdbMatch {
    pub tmdb_id: u64,
    /// Тип, по которому кандидат реально нашёлся: сканер определяет его по пути,
    /// и для мини-сериала в директории с фильмами он ошибается
    pub media_type: MediaType,
    /// Локализованное название (`title` у фильма, `name` у сериала)
    pub title: Option<String>,
    /// Год премьеры фильма или первого выхода сериала
    pub year: Option<u32>,
    pub end_year: Option<u32>,
    pub ongoing: Option<bool>,
    pub overview: Option<String>,
    pub rating: Option<f64>,
    /// Путь постера на TMDB (например, "/abc.jpg")
    pub poster_path: Option<String>,
    /// Путь фонового кадра на TMDB
    pub backdrop_path: Option<String>,
}

/// Сезон сериала из `tv/{id}`
#[derive(Debug, Clone, Deserialize)]
pub struct TmdbSeason {
    pub season_number: u32,
    pub poster_path: Option<String>,
}

#[derive(Deserialize)]
pub struct TvDetails {
    #[serde(default)]
    pub seasons: Vec<TmdbSeason>,
    first_air_date: Option<String>,
    last_air_date: Option<String>,
    status: Option<String>,
    in_production: Option<bool>,
}

impl TvDetails {
    /// Последняя вышедшая серия не означает, что сериал завершён.
    fn ongoing(&self) -> Option<bool> {
        match self.status.as_deref() {
            Some("Ended" | "Canceled") => Some(false),
            Some("Returning Series" | "In Production") => Some(true),
            _ => self.in_production.filter(|ongoing| *ongoing),
        }
    }

    pub fn apply_to(&self, found: &mut TmdbMatch) {
        found.year = date_year(self.first_air_date.as_deref()).or(found.year);
        found.ongoing = self.ongoing();
        found.end_year = if found.ongoing == Some(false) {
            date_year(self.last_air_date.as_deref())
                .filter(|end| found.year.is_none_or(|start| *end >= start))
        } else {
            None
        };
    }
}

fn date_year(date: Option<&str>) -> Option<u32> {
    date.and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .map(|date| date.year())
        .filter(|year| *year > 0)
        .map(|year| year as u32)
}

#[derive(Deserialize)]
struct SearchResponse {
    results: Vec<SearchResult>,
}

/// Один кандидат из выдачи поиска. Поля фильмов и сериалов называются по-разному
/// (`title`/`name`, `release_date`/`first_air_date`) — сводим их алиасами.
#[derive(Deserialize)]
struct SearchResult {
    id: u64,
    #[serde(alias = "name")]
    title: Option<String>,
    #[serde(alias = "original_name")]
    original_title: Option<String>,
    original_language: Option<String>,
    popularity: Option<f64>,
    #[serde(alias = "first_air_date")]
    release_date: Option<String>,
    overview: Option<String>,
    vote_average: Option<f64>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
}

impl SearchResult {
    fn into_match(self, media_type: MediaType) -> TmdbMatch {
        TmdbMatch {
            tmdb_id: self.id,
            media_type,
            title: self.title.filter(|t| !t.trim().is_empty()),
            year: date_year(self.release_date.as_deref()),
            end_year: None,
            ongoing: None,
            overview: self.overview.filter(|o| !o.is_empty()),
            rating: self.vote_average.filter(|v| *v > 0.0),
            poster_path: self.poster_path,
            backdrop_path: self.backdrop_path,
        }
    }
}

/// Клиент TMDB с кэшированием изображений на диск
#[derive(Clone)]
pub struct TmdbClient {
    http: reqwest::Client,
    api_key: String,
    language: String,
    images_dir: PathBuf,
}

impl TmdbClient {
    /// Создаёт клиент, если задан `TMDB_API_KEY`; иначе фича выключена
    pub fn from_config(config: &Config) -> Option<Self> {
        let api_key = config.tmdb_api_key.clone()?;
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .ok()?;

        Some(Self {
            http,
            api_key,
            language: config.tmdb_language.clone(),
            images_dir: config.cache_dir.join("images"),
        })
    }

    /// Директория с закэшированными изображениями
    pub fn images_dir(&self) -> &Path {
        &self.images_dir
    }

    /// Ищет фильм или сериал по названию из имени файла
    pub async fn search(
        &self,
        media_type: &MediaType,
        title: &str,
        year: Option<u32>,
    ) -> Result<Option<TmdbMatch>> {
        let query = normalize_query(title);
        if query.is_empty() {
            return Ok(None);
        }

        let other = match media_type {
            MediaType::Movie => MediaType::TvSeries,
            MediaType::TvSeries => MediaType::Movie,
        };

        if let Some(found) = self
            .search_attempts(media_type, &other, &query, year)
            .await?
        {
            return Ok(Some(found));
        }

        // Fallback для транслитерированных имён: «Za.bortom.2018» даёт запрос
        // «Za bortom», а TMDB в поиске не матчит транслит с русским названием —
        // правильного фильма в выдаче просто нет. Если предпочтительная локаль
        // русская (кириллица), повторяем попытки с запросом, обратным
        // транслитерации: «Za bortom» → «за бортом» находит «За бортом» (2018).
        if !is_cyrillic(&query) && self.language.starts_with("ru") {
            let cyrillic = detranslit(&query);
            if !cyrillic.is_empty() && cyrillic != query {
                if let Some(found) = self
                    .search_attempts(media_type, &other, &cyrillic, year)
                    .await?
                {
                    return Ok(Some(found));
                }
            }
        }

        Ok(None)
    }

    /// Порядок попыток: свой тип с годом → чужой тип с годом → свой тип без года.
    /// Чужой тип с годом идёт раньше поиска без года, потому что тип угадан по
    /// пути и врёт чаще, чем год: «The Shining 1997» в директории с фильмами —
    /// мини-сериал, а поиск по фильмам без года найдёт «Сияние» 1980-го.
    ///
    /// Кандидат принимается только при совпадении названия — точном или по
    /// транслитерации (имя файла «Za.bortom.2018» даёт запрос «Za bortom», а TMDB
    /// не матчит транслит с русским названием): чужой постер и описание хуже
    /// отсутствия метаданных — на экране останется просканированное название, а
    /// пользователь задаст верное через custom_title, и обогащение повторится.
    /// Без этого фильтра запрос «Za bortom» без года схватил «За облаками»
    /// (Beyond the Clouds, 1995) вместо «За бортом» (Overboard, 2018).
    async fn search_attempts(
        &self,
        media_type: &MediaType,
        other: &MediaType,
        query: &str,
        year: Option<u32>,
    ) -> Result<Option<TmdbMatch>> {
        if let Some(year) = year {
            if let Some(found) = self
                .search_typed(media_type, query, Some(year), year)
                .await?
            {
                return Ok(Some(found));
            }
            tokio::time::sleep(REQUEST_DELAY).await;
            if let Some(found) = self.search_typed(other, query, Some(year), year).await? {
                return Ok(Some(found));
            }
            tokio::time::sleep(REQUEST_DELAY).await;
        }

        // Год из имени файла часто врёт — последняя попытка идёт без фильтра,
        // но год всё ещё участвует в ранжировании кандидатов
        self.search_typed(media_type, query, None, year).await
    }

    /// Один запрос поиска по конкретному типу. `filter_year` сужает выдачу на
    /// стороне TMDB, `rank_year` — участвует только в ранжировании кандидатов.
    async fn search_typed(
        &self,
        media_type: &MediaType,
        query: &str,
        filter_year: Option<u32>,
        rank_year: impl Into<Option<u32>>,
    ) -> Result<Option<TmdbMatch>> {
        let rank_year = rank_year.into();
        let (endpoint, year_param) = match media_type {
            MediaType::Movie => ("search/movie", "year"),
            MediaType::TvSeries => ("search/tv", "first_air_date_year"),
        };

        let mut params: Vec<(&str, String)> = vec![
            ("api_key", self.api_key.clone()),
            ("language", self.language.clone()),
            ("query", query.to_string()),
            ("include_adult", "false".to_string()),
        ];
        if let Some(year) = filter_year {
            params.push((year_param, year.to_string()));
        }

        let response = self
            .http
            .get(format!("{API_BASE}/{endpoint}"))
            .query(&params)
            .send()
            .await
            .context("Запрос к TMDB не удался")?;

        if !response.status().is_success() {
            anyhow::bail!("TMDB ответил статусом {}", response.status());
        }

        let body: SearchResponse = response
            .json()
            .await
            .context("Не удалось разобрать ответ TMDB")?;

        // Сначала отбрасываем кандидатов без совпадения названия, потом выбираем
        // лучший из оставшихся: обратный порядок пропустил бы мусор, у которого
        // случайное совпало по году, но не по названию, а популярность выше.
        let best = pick_best(
            body.results
                .into_iter()
                .filter(|r| matches_title(r, query))
                .collect(),
            query,
            rank_year,
        );

        Ok(best.map(|r| r.into_match(media_type.clone())))
    }

    /// Даты, статус и сезоны сериала: поиск этих подробностей не возвращает.
    pub async fn tv_details(&self, tv_id: u64) -> Result<TvDetails> {
        let response = self
            .http
            .get(format!("{API_BASE}/tv/{tv_id}"))
            .query(&[
                ("api_key", self.api_key.as_str()),
                ("language", self.language.as_str()),
            ])
            .send()
            .await
            .context("Запрос подробностей сериала к TMDB не удался")?;

        if !response.status().is_success() {
            anyhow::bail!("TMDB ответил статусом {} на сериал", response.status());
        }

        let body: TvDetails = response
            .json()
            .await
            .context("Не удалось разобрать подробности сериала TMDB")?;

        Ok(body)
    }

    /// Скачивает постер сезона в кэш. Возвращает имя файла для хранения в БД.
    pub async fn cache_season_poster(
        &self,
        tmdb_path: &str,
        series_id: &str,
        season_number: u32,
    ) -> Result<String> {
        self.cache_image(
            tmdb_path,
            POSTER_SIZE,
            &format!("{series_id}-s{season_number}-poster"),
        )
        .await
    }

    /// Скачивает постер в кэш. Возвращает имя файла для хранения в БД.
    pub async fn cache_poster(&self, tmdb_path: &str, media_id: &str) -> Result<String> {
        self.cache_image(tmdb_path, POSTER_SIZE, &format!("{media_id}-poster"))
            .await
    }

    /// Скачивает фоновый кадр в кэш. Возвращает имя файла для хранения в БД.
    pub async fn cache_backdrop(&self, tmdb_path: &str, media_id: &str) -> Result<String> {
        self.cache_image(tmdb_path, BACKDROP_SIZE, &format!("{media_id}-backdrop"))
            .await
    }

    /// Имя файла включает идентификатор картинки на TMDB, поэтому при смене
    /// найденного фильма меняется и имя. Оно попадает в URL (`?v=`), и клиент
    /// не показывает старую обложку из своего кэша (мы отдаём её на неделю).
    async fn cache_image(&self, tmdb_path: &str, size: &str, stem: &str) -> Result<String> {
        let path = Path::new(tmdb_path);
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
        let tmdb_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let file_name = format!("{stem}-{tmdb_stem}.{extension}");

        let bytes = self
            .http
            .get(format!("{IMAGE_BASE}/{size}{tmdb_path}"))
            .send()
            .await
            .context("Не удалось скачать изображение с TMDB")?
            .error_for_status()
            .context("TMDB вернул ошибку на изображение")?
            .bytes()
            .await
            .context("Не удалось прочитать тело изображения")?;

        tokio::fs::create_dir_all(&self.images_dir)
            .await
            .context("Не удалось создать директорию кэша изображений")?;

        // Пишем во временный файл и переименовываем: битый файл не попадёт в кэш,
        // если процесс упадёт посередине записи
        let target = self.images_dir.join(&file_name);
        let temp = self.images_dir.join(format!("{file_name}.part"));
        tokio::fs::write(&temp, &bytes)
            .await
            .context("Не удалось записать изображение в кэш")?;
        tokio::fs::rename(&temp, &target)
            .await
            .context("Не удалось переместить изображение в кэш")?;

        Ok(file_name)
    }
}

/// Выбирает лучшего кандидата из выдачи.
///
/// Первый результат TMDB брать нельзя: API сортирует по популярности, а не так,
/// как выдача на сайте. По запросу «Восьмидесятые» первым идёт турецкий «Seksenler»
/// (у него совпадает только локализованное название), а российский сериал — вторым.
/// Поэтому считаем счёт по совпадениям, а популярность оставляем лишь тай-брейком.
fn pick_best(results: Vec<SearchResult>, query: &str, year: Option<u32>) -> Option<SearchResult> {
    results
        .into_iter()
        .fold(None, |best, candidate| match best {
            Some(best) if rank(&best, query, year) >= rank(&candidate, query, year) => Some(best),
            _ => Some(candidate),
        })
}

/// Совпало ли название кандидата с запросом (оригинальное или локализованное).
/// Сравнивается и посимвольно, и после транслитерации кириллицы: запрос из
/// транслитерированного имени файла («Za bortom») должен находить русский
/// заголовок («За бортом»), а TMDB сам транслит в поиске не учитывает.
fn matches_title(r: &SearchResult, query: &str) -> bool {
    title_matches(r.original_title.as_deref(), query) || title_matches(r.title.as_deref(), query)
}

fn title_matches(title: Option<&str>, query: &str) -> bool {
    title.is_some_and(|t| title_same(t, query))
}

/// Совпадение названий с учётом транслитерации: «За бортом» == «Za bortom»
fn title_same(title: &str, query: &str) -> bool {
    same(title, query) || same(&translit(title), &translit(query))
}

/// Ключ сортировки кандидата: (счёт совпадений, популярность).
/// Популярность в `f64` не `Ord`, поэтому сравниваем кортеж вручную через `partial_cmp`.
fn rank(r: &SearchResult, query: &str, year: Option<u32>) -> (i32, f64) {
    let mut score = 0;

    // Оригинальное название весит больше локализованного: локализованное совпадает
    // и у иностранного сериала, которому русский прокат дал такое же имя.
    // Баллы не суммируются: иначе кандидат, у которого оба названия английские,
    // обгоняет тот же фильм с русским прокатным названием («Boiling Point» /
    // «Точка кипения») только потому, что локализации у него нет.
    if title_matches(r.original_title.as_deref(), query) {
        score += 3;
    } else if title_matches(r.title.as_deref(), query) {
        score += 2;
    }
    // Запрос кириллицей → скорее всего ищем то, что снято на русском
    if is_cyrillic(query) && r.original_language.as_deref() == Some("ru") {
        score += 2;
    }
    if let (Some(year), Some(date)) = (year, r.release_date.as_deref())
        && date.starts_with(&year.to_string())
    {
        score += 2;
    }

    (score, r.popularity.unwrap_or(0.0))
}

/// Сравнение названий без учёта регистра, пунктуации и лишних пробелов
fn same(a: &str, b: &str) -> bool {
    let key = |s: &str| {
        s.to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    key(a) == key(b)
}

fn is_cyrillic(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\u{0400}'..='\u{04FF}'))
}

/// Транслитерирует кириллицу в латиницу для сравнения названий. Схема —
/// самая распространённая в файловых именах: х→x, ц→ts, ч→ch, ш→sh, щ→shch,
/// ю→yu, я→ya, й/ы→y, Ё→e, Ъ/Ь — в пустую. Прочие символы проходят как есть,
/// регистр не важен (сравнение и так без учёта регистра).
fn translit(s: &str) -> String {
    const MAP: &[(&str, &str)] = &[
        ("щ", "shch"),
        ("ж", "zh"),
        ("х", "x"),
        ("ц", "ts"),
        ("ч", "ch"),
        ("ш", "sh"),
        ("ю", "yu"),
        ("я", "ya"),
        ("ё", "e"),
        ("й", "y"),
        ("ъ", ""),
        ("ы", "y"),
        ("ь", ""),
        ("э", "e"),
        ("а", "a"),
        ("б", "b"),
        ("в", "v"),
        ("г", "g"),
        ("д", "d"),
        ("е", "e"),
        ("з", "z"),
        ("и", "i"),
        ("к", "k"),
        ("л", "l"),
        ("м", "m"),
        ("н", "n"),
        ("о", "o"),
        ("п", "p"),
        ("р", "r"),
        ("с", "s"),
        ("т", "t"),
        ("у", "u"),
        ("ф", "f"),
    ];
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let lower = c.to_lowercase().collect::<String>();
        match MAP.iter().find(|(ru, _)| *ru == lower) {
            Some((_, lat)) => out.push_str(lat),
            None => out.push_str(&lower),
        }
    }
    out
}

/// Обратная транслитерация: латиница → кириллица. Используется как fallback
/// поиска, когда имя файла — транслитерация русского названия («Za bortom» →
/// «за бортом»), а TMDB по транслиту не ищет. Многосимвольные сочетания
/// (shch, zh, ts, ch, sh, yu, ya, yo, kh) матчатся раньше одиночных букв.
/// Омонимы (e → е/э, y → и/й, h → х) раскрываются в самый частый вариант:
/// поиск у TMDB нечёткий, а guard совпадения названия всё ещё отсеет мусор.
fn detranslit(s: &str) -> String {
    const DIGRAPHS: &[(&str, &str)] = &[
        ("shch", "щ"),
        ("zh", "ж"),
        ("ts", "ц"),
        ("ch", "ч"),
        ("sh", "ш"),
        ("yu", "ю"),
        ("ya", "я"),
        ("yo", "ё"),
        ("kh", "х"),
    ];
    const SINGLES: &[(char, &str)] = &[
        ('a', "а"),
        ('b', "б"),
        ('v', "в"),
        ('g', "г"),
        ('d', "д"),
        ('e', "е"),
        ('z', "з"),
        ('i', "и"),
        ('k', "к"),
        ('l', "л"),
        ('m', "м"),
        ('n', "н"),
        ('o', "о"),
        ('p', "п"),
        ('r', "р"),
        ('s', "с"),
        ('t', "т"),
        ('u', "у"),
        ('f', "ф"),
        ('h', "х"),
        ('y', "и"),
    ];

    let lower = s.to_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut rest = lower.as_str();
    while !rest.is_empty() {
        // Сначала многосимвольные сочетания: shch длиннее sh и s
        match DIGRAPHS
            .iter()
            .find_map(|(lat, cyr)| rest.strip_prefix(lat).map(|tail| (*cyr, tail)))
        {
            Some((cyr, tail)) => {
                out.push_str(cyr);
                rest = tail;
            }
            None => {
                let c = rest.chars().next().expect("rest не пуст");
                match SINGLES.iter().find(|(ch, _)| *ch == c) {
                    Some((_, cyr)) => out.push_str(cyr),
                    None => out.push(c),
                }
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

/// Приводит название из имени файла к поисковому запросу: убирает мусор релиза,
/// разделители и лишние пробелы. Названия сериалов приходят из имени директории
/// в нижнем регистре — для TMDB регистр не важен.
fn normalize_query(title: &str) -> String {
    crate::scanner::clean_title(title)
        .replace('-', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_query_strips_release_junk() {
        assert_eq!(
            normalize_query("The.Matrix.1080p.BluRay.x264-GROUP"),
            "The Matrix"
        );
        assert_eq!(
            normalize_query("The Secret Life of Pets WEB-DL KP"),
            "The Secret Life of Pets"
        );
        assert_eq!(
            normalize_query("The.Secret.Life.of.Pets.WEB-DLRip.KP"),
            "The Secret Life of Pets"
        );
        assert_eq!(normalize_query("The Matrix [1080p] GROUP"), "The Matrix");
        assert_eq!(normalize_query("Интерстеллар [2014]"), "Интерстеллар");
        assert_eq!(normalize_query("breaking bad"), "breaking bad");
        assert_eq!(
            normalize_query("Chronicles of Narnia Prince Caspian 2008 Open Matte"),
            "Chronicles of Narnia Prince Caspian"
        );
        assert_eq!(
            normalize_query("De l'autre cote du periph 2012 Dub"),
            "De l'autre cote du periph"
        );
    }

    #[test]
    fn normalize_query_preserves_title_context() {
        for (input, expected) in [
            ("Blade Runner 2049", "Blade Runner 2049"),
            ("Blade.Runner.2049.2017.WEB-DL", "Blade Runner 2049"),
            ("Wonder Woman 1984 (2020)", "Wonder Woman 1984"),
            ("Class of 1999", "Class of 1999"),
            ("A Proper Man", "A Proper Man"),
            ("The Sub WEB-DL", "The Sub"),
            ("The Office (US) [1080p]", "The Office (US)"),
            ("Movie Dolby.Vision GROUP", "Movie"),
            ("Movie DDP5.1 GROUP", "Movie"),
            ("Spider-Man WEB-DL", "Spider Man"),
        ] {
            assert_eq!(normalize_query(input), expected, "{input}");
        }
    }

    /// Разбирает кандидатов из настоящего ответа TMDB
    fn candidates(json: &str) -> Vec<SearchResult> {
        serde_json::from_str::<SearchResponse>(json)
            .unwrap()
            .results
    }

    #[test]
    fn search_extracts_movie_and_series_years_from_valid_dates() {
        for (date_field, media_type) in [
            ("release_date", MediaType::Movie),
            ("first_air_date", MediaType::TvSeries),
        ] {
            for (date, expected) in [
                (serde_json::json!("2001-05-18"), Some(2001)),
                (serde_json::json!("2000-02-29"), Some(2000)),
                (serde_json::Value::Null, None),
                (serde_json::json!(""), None),
                (serde_json::json!("unknown"), None),
                (serde_json::json!("2001-02-29"), None),
                (serde_json::json!("0000-01-01"), None),
            ] {
                let candidate: SearchResult = serde_json::from_value(serde_json::json!({
                    "id": 808,
                    (date_field): date,
                }))
                .unwrap();
                assert_eq!(candidate.into_match(media_type.clone()).year, expected);
            }
        }

        let candidate: SearchResult =
            serde_json::from_value(serde_json::json!({"id": 808})).unwrap();
        assert_eq!(candidate.into_match(MediaType::Movie).year, None);
    }

    #[test]
    fn tv_year_ranges_require_a_known_status_and_valid_dates() {
        for (status, production, last_date, expected_end, expected_ongoing) in [
            (
                Some("Ended"),
                Some(false),
                Some("2013-09-29"),
                Some(2013),
                Some(false),
            ),
            (
                Some("Canceled"),
                Some(true),
                Some("2011-01-01"),
                Some(2011),
                Some(false),
            ),
            (
                Some("Returning Series"),
                Some(false),
                Some("2026-01-01"),
                None,
                Some(true),
            ),
            (
                Some("In Production"),
                Some(true),
                Some("2026-01-01"),
                None,
                Some(true),
            ),
            (
                Some("Ended"),
                Some(false),
                Some("2008-12-31"),
                Some(2008),
                Some(false),
            ),
            (
                Some("Ended"),
                Some(false),
                Some("2007-01-01"),
                None,
                Some(false),
            ),
            (
                Some("Ended"),
                Some(false),
                Some("invalid"),
                None,
                Some(false),
            ),
            (Some("Ended"), Some(false), None, None, Some(false)),
            (None, None, Some("2013-09-29"), None, None),
            (Some("Unknown"), Some(false), Some("2013-09-29"), None, None),
            (None, Some(true), Some("2013-09-29"), None, Some(true)),
        ] {
            let details: TvDetails = serde_json::from_value(serde_json::json!({
                "first_air_date": "2008-01-20",
                "last_air_date": last_date,
                "status": status,
                "in_production": production,
            }))
            .unwrap();
            let candidate: SearchResult =
                serde_json::from_value(serde_json::json!({"id": 1396})).unwrap();
            let mut found = candidate.into_match(MediaType::TvSeries);
            details.apply_to(&mut found);
            assert_eq!(found.year, Some(2008));
            assert_eq!(found.end_year, expected_end, "{status:?} {last_date:?}");
            assert_eq!(found.ongoing, expected_ongoing, "{status:?}");
        }
    }

    #[test]
    fn search_preserves_localized_movie_and_series_titles() {
        for (json, media_type, query, expected) in [
            (
                r#"{"results":[{"id":808,"title":"Шрек","original_title":"Shrek"}]}"#,
                MediaType::Movie,
                "Shrek",
                Some("Шрек"),
            ),
            (
                r#"{"results":[{"id":1396,"name":"Во все тяжкие","original_name":"Breaking Bad"}]}"#,
                MediaType::TvSeries,
                "Breaking Bad",
                Some("Во все тяжкие"),
            ),
            (
                r#"{"results":[{"id":1,"title":"  ","original_title":"Untranslated"}]}"#,
                MediaType::Movie,
                "Untranslated",
                None,
            ),
            (
                r#"{"results":[{"id":1,"original_name":"Untranslated"}]}"#,
                MediaType::TvSeries,
                "Untranslated",
                None,
            ),
        ] {
            let found = pick_best(candidates(json), query, None)
                .unwrap()
                .into_match(media_type);
            assert_eq!(found.title.as_deref(), expected);
        }
    }

    /// Реальная выдача `search/tv?language=ru-RU&query=Восьмидесятые`:
    /// турецкий «Seksenler» идёт первым и популярнее, но совпадает у него
    /// только локализованное название.
    #[test]
    fn prefers_original_title_over_popularity() {
        let results = candidates(
            r#"{"results":[
                {"id":50666,"name":"Восьмидесятые","original_name":"Seksenler",
                 "original_language":"tr","popularity":10.88,"first_air_date":"2012-01-24"},
                {"id":62163,"name":"Восьмидесятые","original_name":"Восьмидесятые",
                 "original_language":"ru","popularity":4.55,"first_air_date":"2012-01-30"}
            ]}"#,
        );

        assert_eq!(
            pick_best(results, "Восьмидесятые", None).map(|r| r.id),
            Some(62163)
        );
    }

    #[test]
    fn year_breaks_tie_between_same_titles() {
        let results = candidates(
            r#"{"results":[
                {"id":1,"title":"Дюна","original_title":"Дюна","original_language":"ru",
                 "popularity":50.0,"release_date":"2000-12-03"},
                {"id":2,"title":"Дюна","original_title":"Дюна","original_language":"ru",
                 "popularity":10.0,"release_date":"2021-09-15"}
            ]}"#,
        );

        assert_eq!(
            pick_best(results, "Дюна", Some(2021)).map(|r| r.id),
            Some(2)
        );
    }

    /// Ничего не совпало по названию — остаётся порядок TMDB (по популярности)
    #[test]
    fn falls_back_to_popularity() {
        let results = candidates(
            r#"{"results":[
                {"id":1,"title":"Матрица","original_title":"The Matrix",
                 "original_language":"en","popularity":30.0,"release_date":"1999-03-30"},
                {"id":2,"title":"Матрица времени","original_title":"Before I Fall",
                 "original_language":"en","popularity":5.0,"release_date":"2017-03-02"}
            ]}"#,
        );

        assert_eq!(
            pick_best(results, "Матрица 4к", None).map(|r| r.id),
            Some(1)
        );
    }

    /// Реальная выдача `search/movie?query=The Shining` без года: мини-сериал
    /// 1997-го в ней отсутствует, а фильм 1980-го совпадает по названию.
    /// Кандидат чужого типа принимается только при точном совпадении названия.
    #[test]
    fn cross_type_candidate_requires_title_match() {
        let results = candidates(
            r#"{"results":[
                {"id":1867,"name":"Сияние","original_name":"The Shining",
                 "original_language":"en","popularity":6.76,"first_air_date":"1997-04-27"}
            ]}"#,
        );
        assert!(
            pick_best(results, "The Shining", Some(1997))
                .is_some_and(|r| matches_title(&r, "The Shining"))
        );

        let unrelated = candidates(
            r#"{"results":[
                {"id":42,"name":"Другой сериал","original_name":"Another Show",
                 "original_language":"en","popularity":50.0,"first_air_date":"1997-01-01"}
            ]}"#,
        );
        assert!(
            !pick_best(unrelated, "The Shining", Some(1997))
                .is_some_and(|r| matches_title(&r, "The Shining"))
        );
    }

    #[test]
    fn title_match_ignores_case_and_punctuation() {
        assert!(same("Брат-2", "брат 2"));
        assert!(same("The Matrix", "the matrix"));
        assert!(!same("Матрица", "Матрица времени"));
    }

    #[test]
    fn translit_maps_cyrillic_to_common_latin() {
        assert_eq!(translit("За бортом"), "za bortom");
        assert_eq!(translit("Щелкунчик"), "shchelkunchik");
        assert_eq!(translit("Ёжик"), "ezhik");
        assert_eq!(translit("Подпольная империя"), "podpolnaya imperiya");
        assert_eq!(translit("The Matrix"), "the matrix");
    }

    #[test]
    fn detranslit_maps_latin_back_to_cyrillic() {
        assert_eq!(detranslit("za bortom"), "за бортом");
        assert_eq!(detranslit("shchelkunchik"), "щелкунчик");
        assert_eq!(detranslit("ezhik"), "ежик");
        assert_eq!(detranslit("imperiya"), "империя");
        assert_eq!(detranslit("zerkalo"), "зеркало");
        // Мягкий знак в прямой транслитерации теряется — обратная не restores
        // его, это известное ограничение схемы (ъ/ь → пустая строка)
        assert_eq!(detranslit("podpolnaya"), "подполная");
        // Многосимвольные сочетания не распадаются на одиночные буквы
        assert_eq!(detranslit("cherez"), "через");
        assert_eq!(detranslit("zhenshchina"), "женщина");
        // Не-буквы проходят как есть
        assert_eq!(detranslit("za 2018!"), "за 2018!");
    }

    /// Реальный кейс: TMDB не ищет по транслиту — запрос «Za bortom» не
    /// возвращает «За бортом» (454619) вообще. Fallback транслитерирует запрос
    /// обратно в кириллицу, и поиск уже находит фильм; guard совпадения названия
    /// по-прежнему отсеивает «За облаками» (33517).
    #[test]
    fn detranslit_fallback_query_finds_russian_title() {
        // Выдача по запросу «за бортом» (кириллица): правильный фильм есть
        let results = candidates(
            r#"{"results":[
                {"id":454619,"title":"За бортом","original_title":"Overboard",
                 "original_language":"en","popularity":8.0,"release_date":"2018-04-13"}
            ]}"#,
        );
        let query = detranslit("Za bortom");
        assert_eq!(query, "за бортом");
        let best = pick_best(results, &query, Some(2018));
        assert!(
            best.as_ref().is_some_and(|r| matches_title(r, &query)),
            "победитель обязан совпадать с кириллическим запросом"
        );
        assert_eq!(best.map(|r| r.id), Some(454619));

        // А выдача по исходному латинскому запросу правильного фильма не содержит —
        // без fallback «За бортом» не нашлось бы. Фильтрация по совпадению
        // названия (guard) происходит в search_typed до pick_best
        let latin_results = candidates(
            r#"{"results":[
                {"id":33517,"title":"За облаками","original_title":"Al di là delle nuvole",
                 "original_language":"fr","popularity":3.0,"release_date":"1995-01-01"}
            ]}"#,
        );
        let filtered: Vec<_> = latin_results
            .into_iter()
            .filter(|r| matches_title(r, "Za bortom"))
            .collect();
        assert!(pick_best(filtered, "Za bortom", Some(2018)).is_none());
    }

    /// Реальный кейс: файл «Za.bortom.2018» → запрос «Za bortom» латиницей.
    /// TMDB не матчит транслит с русским названием, а fallback-поиск без года
    /// раньше принял «За облаками» (Beyond the Clouds, 1995) вместо
    /// «За бортом» (Overboard, 2018). Теперь совпадение по транслитерации
    /// даёт «За бортом», а «За облаками» отсеивается.
    #[test]
    fn transliterated_query_matches_russian_title_and_rejects_lookalike() {
        let results = candidates(
            r#"{"results":[
                {"id":33517,"title":"За облаками","original_title":"Al di là delle nuvole",
                 "original_language":"fr","popularity":3.0,"release_date":"1995-01-01"},
                {"id":454619,"title":"За бортом","original_title":"Overboard",
                 "original_language":"en","popularity":8.0,"release_date":"2018-04-25"}
            ]}"#,
        );
        let best = pick_best(results, "Za bortom", Some(2018));
        let id = best.as_ref().map(|r| r.id);
        assert!(
            best.is_some_and(|r| matches_title(&r, "Za bortom")),
            "победитель обязан совпадать с запросом по названию (в т.ч. транслитом)"
        );
        assert_eq!(id, Some(454619));
    }
}

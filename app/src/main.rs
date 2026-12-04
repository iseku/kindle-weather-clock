use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, FixedOffset, NaiveDate, Timelike, Utc};
use serde::Deserialize;
use slint::{ModelRc, SharedString, Timer, TimerMode, VecModel};
use lunar_rs::Solar;

slint::include_modules!();

/// 界面字体直接用设备自带的，不打包字库。
///
/// 中文固件带「华文中圆体」（STZhongyuan，圆体），其他机型退回「华文黑体」。
/// 每项是（常规, 粗体）：粗体那支交给 Slint 的字体链，`font-weight: 700` 时选中它，
/// 目前只有日历格子里的农历小字用得到。
#[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
const FONT_CANDIDATES: &[(&str, &str, &str)] = &[
    (
        "/var/local/font/mnt/zh-Hans_font/fonts/STYuanMedium.ttf",
        "/var/local/font/mnt/zh-Hans_font/fonts/STYuanBold.ttf",
        "STYuan",
    ),
    (
        "/usr/java/lib/fonts/STHeitiMedium.ttf",
        "/usr/java/lib/fonts/STHeitiBold.ttf",
        "STHeiti",
    ),
];

#[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
static mut KINDLE_BACKEND: *const slint_backend_kindle::KindleBackend = std::ptr::null();

/// 实时天气城市码
const CITY_REALTIME: &str = "101120107";
/// 三天预报城市码（itboy 只支持市级）
const CITY_FORECAST: &str = "101120101";

const CLOCK_INTERVAL: Duration = Duration::from_secs(1);
const WEATHER_INTERVAL: Duration = Duration::from_secs(600);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

/// 每取几次天气做一次全屏 GC16 刷新。取数间隔 10 分钟，
/// 所以 6 次正好是一小时一次全刷，其余时候只走局部刷新。
const WEATHER_FULL_REFRESH_EVERY: u64 = 6;
/// 天气刷新计数器（跨线程累加，只在取数回来那一刻改）
static WEATHER_REFRESH_TICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 本轮刷新的开始时刻（epoch 秒，0 = 空闲）。UI 的「刷新中」状态靠它兜底：
/// 取数线程万一卡死在 DNS 里（历史上真发生过，挂了 2.5 小时），
/// 这个状态会一直亮着、按钮永远点不动，必须能超时自解。
static REFRESH_STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// ---------- 天气数据结构 ----------

#[derive(Deserialize)]
struct Sk2d {
    #[serde(default)]
    temp: String,
    #[serde(default)]
    WD: String,
    #[serde(default)]
    WS: String,
    #[serde(default)]
    SD: String,
    #[serde(default)]
    qy: String,
    #[serde(default)]
    weather: String,
    #[serde(default)]
    aqi: String,
}

#[derive(Deserialize)]
struct ItboyResponse {
    #[serde(default)]
    data: ItboyData,
}

#[derive(Deserialize, Default)]
struct ItboyData {
    #[serde(default)]
    forecast: Vec<ItboyDay>,
}

#[derive(Deserialize)]
struct ItboyDay {
    #[serde(default)]
    week: String,
    #[serde(rename = "type", default)]
    weather_type: String,
    #[serde(default)]
    high: String,
    #[serde(default)]
    low: String,
}

// ---------- 天气获取 ----------

fn fetch_realtime(agent: &ureq::Agent) -> Option<Sk2d> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let url = format!("http://d1.weather.com.cn/sk_2d/{CITY_REALTIME}.html?_={ts}000");
    let resp = agent
        .get(&url)
        .set("User-Agent", "Mozilla/5.0")
        .set("Referer", "http://www.weather.com.cn/")
        .call()
        .ok()?;
    let text = resp.into_string().ok()?;
    let json = text.trim().strip_prefix("var dataSK=")?.trim_end_matches(';');
    serde_json::from_str(json).ok()
}

fn fetch_forecast(agent: &ureq::Agent) -> Vec<ItboyDay> {
    let url = format!("http://t.weather.itboy.net/api/weather/city/{CITY_FORECAST}");
    let resp = match agent.get(&url).call() {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    let body: ItboyResponse = match resp.into_json() {
        Ok(b) => b,
        Err(_) => return vec![],
    };
    body.data.forecast.into_iter().take(3).collect()
}

/// 天气文本 → 图标名
fn weather_kind(weather: &str) -> &'static str {
    if weather.contains("雷") {
        "cloud-lightning"
    } else if weather.contains("冰雹") {
        "cloud-hail"
    } else if weather.contains("雪") {
        // 含「雨夹雪」「阵雪」「小到中雪」等
        "snowflake"
    } else if weather.contains("雨") {
        if weather.contains("风") {
            "cloud-rain-wind"
        } else {
            "cloud-rain"
        }
    } else if weather.contains("雾") || weather.contains("霾") {
        "cloud-fog"
    } else if weather.contains("沙") || weather.contains("尘") {
        // 浮尘 / 扬沙 / 沙尘暴
        "haze"
    } else if weather.contains("风") {
        // 大风 / 风
        "wind"
    } else if weather.contains("云") {
        // 多云 / 少云 / 晴间多云
        "cloud-sun"
    } else if weather.contains("晴") {
        "sun"
    } else {
        // 阴 / 未知
        "cloud"
    }
}

// ---------- 按需联网 ----------
// /proc/net/route 的 Destination 为 00000000 即默认路由，说明当前连着网。

fn has_default_route() -> bool {
    std::fs::read_to_string("/proc/net/route")
        .map(|s| {
            s.lines()
                .skip(1)
                .any(|l| l.split_whitespace().nth(1) == Some("00000000"))
        })
        .unwrap_or(false)
}

/// 跑外部命令并限时。lipc 实测能卡两分钟不返回（关闭 WiFi 时等 framework 响应），
/// 卡住会把取数线程一起拖死，超过 timeout 直接 kill。
fn run_with_timeout(cmd: &mut std::process::Command, timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    Some(out.trim().to_string())
}

fn set_wifi(on: bool) {
    let _ = run_with_timeout(
        std::process::Command::new("lipc-set-prop").args([
            "com.lab126.cmd",
            "wirelessEnable",
            if on { "1" } else { "0" },
        ]),
        Duration::from_secs(8),
    );
}

/// 取数日志：带东八区时间戳，写进 run-kwc.sh 重定向的 kwc.log，
/// 用来验证「有没有按时开 WiFi 取到天气」。
fn log(msg: &str) {
    eprintln!("[{}] {}", now_east8().format("%m-%d %H:%M:%S"), msg);
}

/// 上网取数据：本来没网就开 WiFi 取数，取完按系统原状恢复；
/// 本来有网就不动它，取完也不关 —— WiFi 开关完全交给用户手动控制。
///
/// 实测飞行模式关闭后要约 30 秒才真正能联网（不只关联，DNS/路由也要就绪），
/// 所以等到默认路由出现后还要再稳 3 秒，总共最多等 45 秒；等不到就直接跳过，
/// 保留上一次的天气数据，不拿陈旧连接去撞墙。
fn with_network(mut f: impl FnMut() -> bool) -> bool {
    // 记住取数前系统 WiFi 是开是关：取完按原样恢复，不主动改用户状态。
    let was_on = wifi_is_on();
    if !has_default_route() {
        log("无网，打开 WiFi");
        set_wifi(true);
        // 实测关飞行模式后约 6 秒能正常联网，放宽到最多等 15 秒
        let mut ready = false;
        for _ in 0..30 {
            if has_default_route() {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        if !ready {
            log("等网超时（15 秒），本次跳过联网更新");
            set_wifi(was_on); // 等网失败，恢复原状
            return f();
        }
        log("网络就绪");
        // 路由出现后再稳 5 秒。实测路由 7 秒左右出现、DNS 5 秒就能解析，
        // 5 秒足够；之前以为每轮第一发必失败是这里等得不够，加到 10 秒毫无效果，
        // 真正的原因是连接池里的死连接（见 AgentBuilder 处的注释）。
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    let mut ok = f();
    if !ok {
        // 兜底重试一次。历史上每轮第一发必失败，原因已查明是连接池里的死连接
        // （见 AgentBuilder 处注释），修掉后正常不会再走到这里。
        log("取数失败，3 秒后重试");
        std::thread::sleep(std::time::Duration::from_secs(3));
        ok = f();
    }
    // 取完恢复系统原来的 WiFi 状态：原来关的就关回去，原来开的保持开。
    // 这样启动时不再自动关 WiFi，UI 上的开关完全手动。
    if was_on {
        set_wifi(true);
    } else {
        set_wifi(false);
        log("关闭 WiFi");
    }
    ok
}

fn wifi_is_on() -> bool {
    run_with_timeout(
        std::process::Command::new("lipc-get-prop").args(["com.lab126.cmd", "wirelessEnable"]),
        Duration::from_secs(5),
    )
    .map(|s| s == "1")
    .unwrap_or(false)
}

fn wifi_label() -> String {
    if wifi_is_on() {
        "WiFi".to_string()
    } else {
        "飞行".to_string()
    }
}

/// 一次取数拿到的全部数据（纯值类型，可以跨线程传）
struct Snapshot {
    sk: Option<Sk2d>,
    location: String,
    battery: String,
    forecast: Vec<ItboyDay>,
    wifi: String,
}

/// 在后台线程里跑：只做网络和文件 IO，不碰任何 Slint 类型。
///
/// ponytail: 网络请求会永久卡死（实测主线程 wchan=sk_wait_data 挂了 2.5 小时，
/// musl 的 DNS 解析不受 ureq 超时覆盖），所以绝不能留在 UI 线程上 ——
/// 一卡住连时钟都停了。
fn fetch_snapshot(agent: &ureq::Agent) -> Snapshot {
    let mut snap = Snapshot {
        sk: None,
        location: String::new(),
        battery: String::new(),
        forecast: Vec::new(),
        wifi: String::new(),
    };
    with_network(|| {
        snap.sk = fetch_realtime(agent);
        match &snap.sk {
            Some(sk) => log(&format!(
                "实况 {} {}℃ 湿度{} 风{}{}",
                sk.weather, sk.temp, sk.SD, sk.WD, sk.WS
            )),
            None => log("实况取数失败，保留上次数据"),
        }
        snap.location = fetch_location(agent);
        snap.forecast = fetch_forecast(agent);
        snap.sk.is_some()
    });
    snap.battery = fetch_battery();
    snap.wifi = wifi_label();
    snap
}

/// 主线程：把取到的数据写进 UI 属性。
fn apply_snapshot(app: &AppWindow, snap: Snapshot) {
    if let Some(sk) = snap.sk {
        app.set_weather_kind(SharedString::from(weather_kind(&sk.weather)));
        app.set_weather_text(SharedString::from(sk.weather.clone()));
        app.set_temp(SharedString::from(format!("{}℃", sk.temp)));
        app.set_wind_dir(SharedString::from(sk.WD.clone()));
        app.set_wind_force(SharedString::from(sk.WS.clone()));
        app.set_humidity(SharedString::from(format!("{}%", sk.SD.trim_end_matches('%'))));
    }
    app.set_location(SharedString::from(snap.location));
    app.set_battery(SharedString::from(snap.battery));
    app.set_wifi(SharedString::from(snap.wifi));
    let rows: Vec<ForecastDay> = snap
        .forecast
        .into_iter()
        .map(|d| ForecastDay {
            week: SharedString::from(d.week),
            icon: SharedString::from(weather_kind(&d.weather_type)),
            text: SharedString::from(d.weather_type),
            low: SharedString::from(d.low.replace('℃', "")),
            high: SharedString::from(d.high.replace('℃', "")),
        })
        .collect();
    app.set_forecast(ModelRc::new(VecModel::from(rows)));
}

/// 起线程取数，回来后回主线程刷新。
///
/// `busy` 存本轮开始的 epoch 秒；超过 300 秒仍是旧值说明上一轮卡死了，
/// 允许再起一轮（卡住的线程救不回来，但界面不会跟着停）。
fn spawn_weather_update(
    weak: slint::Weak<AppWindow>,
    agent: ureq::Agent,
    busy: std::sync::Arc<std::sync::atomic::AtomicU64>,
    force_full: bool,
) {
    use std::sync::atomic::Ordering;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let prev = busy.load(Ordering::Relaxed);
    if prev != 0 && now < prev + 300 {
        log("上一轮取数还没回来，跳过");
        return;
    }
    busy.store(now, Ordering::Relaxed);
    REFRESH_STARTED.store(now, Ordering::Relaxed);
    // 立刻点亮「刷新中」：WiFi 关着时一轮要十几秒（开网 6 秒 + 等就绪 10 秒），
    // 没有反馈用户会以为没点上，反复戳按钮。
    if let Some(app) = weak.upgrade() {
        app.set_refreshing(true);
    }
    std::thread::spawn(move || {
        let snap = fetch_snapshot(&agent);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = weak.upgrade() {
                apply_snapshot(&app, snap);
                #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
                {
                    // 天气每 10 分钟才变一次，屏幕上只有温度/湿度这些字在换，
                    // 局部刷新足够干净（每分钟走的时钟验证过，没肉眼可见残影）。
                    // 攒到第 6 次（= 一小时）才走一次 GC16 全刷，把长期累积的
                    // 底灰彻底清掉，也省下每 10 分钟一次的全屏闪烁。
                    let n = WEATHER_REFRESH_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
                    if force_full || n % WEATHER_FULL_REFRESH_EVERY == 0 {
                        unsafe {
                            (&*KINDLE_BACKEND).request_full_refresh();
                        }
                    }
                }
            }
            if let Some(app) = weak.upgrade() {
                app.set_refreshing(false);
            }
            REFRESH_STARTED.store(0, Ordering::Relaxed);
            busy.store(0, Ordering::Relaxed);
        });
    });
}

// ---------- 时钟 + 农历 ----------

/// day_changed 为 false 时只更新时间，不重建日历。
/// ponytail: 日历是 ModelRc，每次新建对象都会让 Slint 判定属性变更并重绘整块日历，
/// 而本函数被 1s 定时器调用 —— 不拦住的话墨水屏每秒刷一次大区域，实测一晚掉 33% 电。
fn update_clock(app: &AppWindow, now: &chrono::DateTime<FixedOffset>, day_changed: bool) {
    app.set_time(SharedString::from(format!(
        "{:02}:{:02}",
        now.hour(),
        now.minute()
    )));
    if !day_changed {
        return;
    }
    let weekday = match now.weekday() {
        chrono::Weekday::Mon => "星期一",
        chrono::Weekday::Tue => "星期二",
        chrono::Weekday::Wed => "星期三",
        chrono::Weekday::Thu => "星期四",
        chrono::Weekday::Fri => "星期五",
        chrono::Weekday::Sat => "星期六",
        chrono::Weekday::Sun => "星期日",
    };
    app.set_date(SharedString::from(format!(
        "{}年{}月{}日 {}",
        now.year(),
        now.month(),
        now.day(),
        weekday
    )));

    // 农历
    let solar = Solar::from_ymd(now.year() as i32, now.month() as i32, now.day() as i32).unwrap();
    let lunar = solar.lunar();
    app.set_lunar(SharedString::from(format!(
        "农历 {}月{}",
        lunar.month_in_chinese(),
        lunar.day_in_chinese()
    )));

    // 整月日历
    app.set_calendar(ModelRc::new(VecModel::from(build_calendar(&now))));

    let mut festivals: Vec<String> = lunar.festivals().iter().map(|s| s.to_string()).collect();
    if let Some(jq) = lunar.current_jie_qi() {
        festivals.push(jq.name().to_string());
    }
    app.set_festival(SharedString::from(
        festivals.first().cloned().unwrap_or_default(),
    ));

    app.set_yi(SharedString::from(lunar.day_yi().join(" ")));
    app.set_ji(SharedString::from(lunar.day_ji().join(" ")));
}

// Kindle 系统时钟是 UTC，固定东八区
fn now_east8() -> chrono::DateTime<FixedOffset> {
    Utc::now().with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap())
}

// ---------- 整月日历 ----------

fn build_calendar(now: &chrono::DateTime<FixedOffset>) -> Vec<CalendarRow> {
    let year = now.year();
    let month = now.month();
    let today = now.day();
    let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
    // 12 月的「下个月 1 号」必须进位到次年 1 月 1 日，否则 next < first，
    // num_days() 为负、as usize 回绕成巨大值，d 循环超出当月天数，
    // Solar::from_ymd 收到 day=32 直接 panic（12 月专属 bug）。
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let next = NaiveDate::from_ymd_opt(next_year, next_month, 1).unwrap();
    let days_in_month = (next - first).num_days() as usize;
    let first_weekday = first.weekday().num_days_from_sunday() as usize;

    let mut days: Vec<CalendarDay> = Vec::new();
    let blank = || CalendarDay {
        day: SharedString::new(),
        label: SharedString::new(),
        is_today: false,
    };
    for _ in 0..first_weekday {
        days.push(blank());
    }
    for d in 1..=days_in_month {
        let solar = Solar::from_ymd(year, month as i32, d as i32).unwrap();
        let lunar = solar.lunar();
        let label = if let Some(fest) = lunar.festivals().first() {
            SharedString::from(*fest)
        } else {
            SharedString::from(lunar.day_in_chinese())
        };
        days.push(CalendarDay {
            day: SharedString::from(d.to_string()),
            label,
            is_today: d as u32 == today,
        });
    }
    while days.len() % 7 != 0 {
        days.push(blank());
    }
    days.chunks(7)
        .map(|c| CalendarRow {
            cells: ModelRc::new(VecModel::from(c.to_vec())),
        })
        .collect()
}

// ---------- 地理位置（IP 定位） ----------

fn fetch_location(agent: &ureq::Agent) -> String {
    // IP 定位几乎不随时间变：成功取到一次就缓存，之后每轮少发一次请求，
    // 也就少一次卡死的机会（cip.cc 的 DNS 卡死过一次）。
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(v) = CACHE.get() {
        return v.clone();
    }
    if let Ok(resp) = agent.get("http://cip.cc/").call() {
        if let Ok(text) = resp.into_string() {
            if let Some(city) = parse_city(&text) {
                let _ = CACHE.set(city.clone());
                return city;
            }
        }
    }
    "北京".to_string()
}

/// 从 cip.cc 的纯文本里取城市名。
///
/// 返回形如 `地址	: 中国 山东 济南` / `数据三	: 中国 山东省 济南市 | 联通`，
/// 取最后一级地名并去掉「市」字；中间出现「中国」这类项直接跳过。
fn parse_city(text: &str) -> Option<String> {
    let line = text.lines().find(|l| l.starts_with("地址"))?;
    let value = line.split([':', '：']).nth(1)?;
    let city = value.split_whitespace().rev().find(|t| *t != "中国")?;
    let city = city.split('|').next()?.trim().trim_end_matches('市');
    (!city.is_empty()).then(|| city.to_string())
}

// ---------- 电量 ----------

const FL_MAX: i32 = 24;

fn read_frontlight() -> Option<i32> {
    run_with_timeout(
        std::process::Command::new("lipc-get-prop").args(["com.lab126.powerd", "flIntensity"]),
        Duration::from_secs(5),
    )?
    .parse()
    .ok()
}

const FL_BRIGHTNESS: &str = "/sys/class/backlight/max77696-bl/brightness";

fn set_frontlight(v: i32) {
    let v = v.clamp(0, FL_MAX);
    // lipc 的 0 档实际写 sysfs brightness=1（PWM 最低档，暗处仍有微光），
    // 只有直写 sysfs 0 才是真正关断前光。
    if v == 0 {
        let _ = std::fs::write(FL_BRIGHTNESS, "0");
        return;
    }
    let _ = run_with_timeout(
        std::process::Command::new("lipc-set-prop")
            .args(["com.lab126.powerd", "flIntensity"])
            .arg(v.to_string()),
        Duration::from_secs(5),
    );
}

fn fetch_battery() -> String {
    // Kindle(PW2): max77696-battery/capacity；其他机型也走同目录，遍历取第一个可解析的
    if let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") {
        for e in entries.flatten() {
            let p = e.path().join("capacity");
            if let Ok(s) = std::fs::read_to_string(&p) {
                if let Ok(n) = s.trim().parse::<u32>() {
                    return format!("电量 {}%", n);
                }
            }
        }
    }
    String::new()
}

// ---------- 主入口 ----------

fn main() {
    // 横屏：framebuffer 的 vinfo 保持驱动原生（758x1024），
    // 由后端在写入时旋转 90°，程序退出后书库不受影响。
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    {
        unsafe {
            std::env::set_var("KWC_WIDTH", "1024");
            std::env::set_var("KWC_HEIGHT", "758");
        }
    }

    // Kindle 后端：必须先 install 设置全局 platform，再创建组件
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    let mut app_label_font = String::new();
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    let backend = {
        let (regular, bold, bold_family) = FONT_CANDIDATES
            .iter()
            .copied()
            .find(|(regular, _, _)| std::path::Path::new(regular).exists())
            .expect("kindle has no usable CJK system font");
        // 粗体那支放进字体链：font-weight: 700 时按字重选中（日历小字靠它，16px 下细笔画
        // 在黑白二值渲染里会直接消失，粗一点才看得见）
        if std::path::Path::new(bold).exists() {
            // SAFETY: 启动早期设置，此时 Slint 还没读这个变量
            unsafe {
                std::env::set_var("SLINT_FONT_PATH", bold);
            }
        }
        let b = slint_backend_kindle::install_with_font_path(std::path::Path::new(regular))
            .expect("failed to install Kindle backend");
        app_label_font = bold_family.to_string();
        b.set_black_and_white(true);
        Arc::new(b)
    };

    let app = AppWindow::new().expect("failed to create AppWindow");
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    app.set_label_font(app_label_font.as_str().into());

    // ponytail: 必须带超时。合盖休眠唤醒后 WiFi 未就绪时，无超时的 socket 读会永久阻塞
    // 在 sk_wait_data，主线程冻结 → 时钟定时器一起停，屏幕从此再不刷新。
    //
    // max_idle_connections(0) 关掉连接池：这个 agent 全局复用，而取完数会把 WiFi
    // 关掉（或用户手动关），池里 keep-alive 的连接必然已经失效。默认配置下下一轮
    // 第一发会先尝试复用那条死连接、失败了再重连，于是每 10 分钟必然多一次失败和
    // 一次 3 秒重试（实测每轮日志都长这样，跟等多久无关——11:18 那轮 WiFi 本来就是
    // 开着的也照样失败）。每 10 分钟才取一次，复用连接毫无价值。
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout_read(std::time::Duration::from_secs(10))
        .timeout_write(std::time::Duration::from_secs(10))
        .max_idle_connections(0)
        .build();

    // 后台线程监听输入事件（电源键/触屏），设标志位；主线程定时器检查并全刷
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    let wake_flag = {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag);
        std::thread::spawn(move || {
            use std::io::Read;
            let log = |msg: &str| {
                let _ = std::fs::OpenOptions::new()
                    .create(true).append(true)
                    .open("/mnt/us/kwc-wake.log")
                    .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
            };
            log("thread started\n");
            for dev in ["/dev/input/event0", "/dev/input/event1"] {
                match std::fs::File::open(dev) {
                    Ok(mut f) => {
                        log(&format!("opened {}\n", dev));
                        let mut buf = [0u8; 16];
                        loop {
                            match f.read(&mut buf) {
                                Ok(16) => {
                                    log("event received!\n");
                                    flag_clone.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                Ok(n) => { log(&format!("short read {} bytes, break\n", n)); break; }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    std::thread::sleep(std::time::Duration::from_millis(100));
                                }
                                Err(e) => { log(&format!("error: {}, break\n", e)); break; }
                            }
                        }
                    }
                    Err(e) => log(&format!("failed to open {}: {}\n", dev, e)),
                }
            }
            log("thread exiting\n");
        });
        flag
    };

    // 设置全局指针（mem::forget 保证永不释放）
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    {
        unsafe { KINDLE_BACKEND = &*backend as *const slint_backend_kindle::KindleBackend; }
    }
    std::mem::forget(backend);

    // 初始刷新
    let weather_busy = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    update_clock(&app, &now_east8(), true);
    // 首帧之后补一次 GC16 全刷（屏幕上原本是书库首页，局部刷新会留下淡淡残影）。
    // 不能在这里直接请求：此时 Slint 还没渲染出第一帧，全刷区域和画面状态都不对。
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
    let first_frame_pending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    spawn_weather_update(app.as_weak(), agent.clone(), weather_busy.clone(), false);

    // 亮度控制 + 退出
    {
        let fl = read_frontlight().unwrap_or(20);
        app.set_brightness(fl);
        set_frontlight(fl); // 启动时把 sysfs 对齐到 UI 值（0 档必须直写 0）

        let weak = app.as_weak();
        app.on_brightness_up(move || {
            if let Some(app) = weak.upgrade() {
                let v = (app.get_brightness() + 4).min(FL_MAX);
                set_frontlight(v);
                app.set_brightness(v);
            }
        });

        let weak = app.as_weak();
        app.on_brightness_down(move || {
            if let Some(app) = weak.upgrade() {
                let v = (app.get_brightness() - 4).max(0);
                set_frontlight(v);
                app.set_brightness(v);
            }
        });

        // 短按刷新图标：立刻重取一次天气，并强制一次 GC16 全刷（手动操作要立刻见效，
        // 不必等下一个整点）。上一轮还没回来时 spawn_weather_update 会自己跳过。
        app.on_refresh_weather({
            let weak = app.as_weak();
            let agent = agent.clone();
            let weather_busy = weather_busy.clone();
            move || {
                log("手动刷新");
                spawn_weather_update(
                    weak.clone(),
                    agent.clone(),
                    weather_busy.clone(),
                    true,
                );
            }
        });

        app.on_quit({
            let weak = app.as_weak();
            move || {
                // 42 = 主动退出；run-kwc.sh 收到后恢复 Kindle 系统并不再重启。
                // framebuffer 的 vinfo 我们一个字都没改，无需还原。
                // 退出要等 30 秒让 cvm 消化积压事件，先盖一层提示，
                // 免得用户对着白屏以为死机了。
                if let Some(app) = weak.upgrade() {
                    app.set_quitting(true);
                }
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(600));
                    let _ = slint::invoke_from_event_loop(|| {
                        #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
                        unsafe {
                            (&*KINDLE_BACKEND).request_full_refresh();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(600));
                        std::process::exit(42);
                    });
                });
            }
        });

        // 点「WiFi / 飞行」开关无线。lipc-set-prop 会阻塞几秒，放后台线程，
        // 完成后回 UI 线程更新文字。
        // 一次切换要跑好几秒（wifi_is_on 5s + set_wifi 8s 超时），期间用户看不到任何
        // 变化就会连点，几次点击各起一个线程互相覆盖状态。所以：按下立刻改文字给出反馈，
        // 并加单飞标志，切换没结束前忽略后续点击。
        app.on_toggle_wifi({
            let weak = app.as_weak();
            let toggling = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            move || {
                use std::sync::atomic::Ordering;
                if toggling.swap(true, Ordering::SeqCst) {
                    return;
                }
                let weak = weak.clone();
                let toggling = toggling.clone();
                let pending = SharedString::from("切换…");
                if let Some(app) = weak.upgrade() {
                    app.set_wifi(pending);
                }
                std::thread::spawn(move || {
                    let target = !wifi_is_on();
                    set_wifi(target);
                    std::thread::sleep(Duration::from_secs(1));
                    let label = SharedString::from(wifi_label());
                    let weak_ui = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak_ui.upgrade() {
                            app.set_wifi(label);
                        }
                    });
                    toggling.store(false, Ordering::SeqCst);
                });
            }
        });
    }

    // 时钟定时器（1s）+ 唤醒标志检查
    {
        let weak = app.as_weak();
        #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
        let wake_flag = Arc::clone(&wake_flag);
        #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
        let first_frame_pending = Arc::clone(&first_frame_pending);
        let mut last_day = 0i32;
        let clock_timer = Timer::default();
        clock_timer.start(TimerMode::Repeated, CLOCK_INTERVAL, move || {
            if let Some(app) = weak.upgrade() {
                let now = now_east8();
                let day = now.day() as i32;
                let day_changed = day != last_day;
                last_day = day;
                update_clock(&app, &now, day_changed);
                #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
                if wake_flag.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    unsafe { (&*KINDLE_BACKEND).request_full_refresh(); }
                }
                // 第一帧已经画上去了（定时器在事件循环里跑），这时补一次全刷清掉
                // 屏幕上前一个界面的残影
                #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
                if first_frame_pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    unsafe { (&*KINDLE_BACKEND).request_full_refresh(); }
                }
                // 「刷新中」超时兜底：取数线程曾经卡在 DNS 里挂过两个多小时，
                // 那时按钮会一直转、一直点不动。超过 5 分钟就当它没回来，
                // 把状态熄灭，让用户还能再点一次（卡住的线程本身救不回来）。
                let started = REFRESH_STARTED.load(std::sync::atomic::Ordering::Relaxed);
                if started != 0 {
                    let now_s = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    if now_s > started + 300 {
                        REFRESH_STARTED.store(0, std::sync::atomic::Ordering::Relaxed);
                        app.set_refreshing(false);
                        log("刷新超时，状态复位");
                    }
                }
            }
        });
        std::mem::forget(clock_timer);
    }

    // 天气定时器（10min）+ 全刷
    {
        let weak = app.as_weak();
        let agent = agent.clone();
        let weather_busy = weather_busy.clone();
        #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "musl"))]
        let weather_timer = {
            let t = Timer::default();
            t.start(TimerMode::Repeated, WEATHER_INTERVAL, move || {
                spawn_weather_update(weak.clone(), agent.clone(), weather_busy.clone(), false);
            });
            t
        };
        std::mem::forget(weather_timer);
    }

    app.run().expect("failed to run event loop");
}

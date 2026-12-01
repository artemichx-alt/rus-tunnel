use core::{ping_server, start_client, ClientConfig, ClientHandle};
use jni::objects::{JClass, JLongArray, JString};
use jni::sys::{jboolean, jint, jlong, jstring};
use jni::JNIEnv;
use std::ffi::CString;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static HANDLE: OnceLock<Mutex<Option<ClientHandle>>> = OnceLock::new();
static TUN_LIB: OnceLock<Mutex<Option<usize>>> = OnceLock::new();

fn rt() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

fn handle_slot() -> &'static Mutex<Option<ClientHandle>> {
    HANDLE.get_or_init(|| Mutex::new(None))
}

fn tun_lib_slot() -> &'static Mutex<Option<usize>> {
    TUN_LIB.get_or_init(|| Mutex::new(None))
}

#[no_mangle]
pub extern "system" fn Java_com_rustunnel_app_NativeBridge_startClient(
    mut env: JNIEnv,
    _class: JClass,
    host: JString,
    port: jint,
    token: JString,
    socks_bind: JString,
    use_yamux: jboolean,
) -> jstring {
    let host_s: String = match env.get_string(&host) {
        Ok(s) => s.into(),
        Err(e) => return env.new_string(format!("ERR: {}", e)).unwrap().into_raw(),
    };
    let token_s: String = match env.get_string(&token) {
        Ok(s) => s.into(),
        Err(e) => return env.new_string(format!("ERR: {}", e)).unwrap().into_raw(),
    };
    let socks_s: String = match env.get_string(&socks_bind) {
        Ok(s) => s.into(),
        Err(e) => return env.new_string(format!("ERR: {}", e)).unwrap().into_raw(),
    };

    let mut guard = handle_slot().lock().unwrap();
    if let Some(mut old) = guard.take() {
        old.stop();
    }

    let cfg = ClientConfig {
        server_host: host_s,
        server_port: port as u16,
        token: token_s,
        socks_bind: socks_s,
        http_bind: String::new(),
        use_yamux: use_yamux != 0,
    };

    let msg = match rt().block_on(start_client(cfg)) {
        Ok(h) => {
            *guard = Some(h);
            "OK".to_string()
        }
        Err(e) => format!("ERR: {}", e),
    };

    env.new_string(msg).unwrap().into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_rustunnel_app_NativeBridge_stopClient(
    _env: JNIEnv,
    _class: JClass,
) {
    let mut guard = handle_slot().lock().unwrap();
    if let Some(mut h) = guard.take() {
        h.stop();
    }
}

#[no_mangle]
pub extern "system" fn Java_com_rustunnel_app_NativeBridge_getStats<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> JLongArray<'local> {
    let arr = env.new_long_array(3).unwrap();
    let guard = handle_slot().lock().unwrap();
    let vals: [jlong; 3] = if let Some(h) = guard.as_ref() {
        [
            h.stats.tx_bytes.load(Ordering::Relaxed) as jlong,
            h.stats.rx_bytes.load(Ordering::Relaxed) as jlong,
            h.stats.active_conns.load(Ordering::Relaxed) as jlong,
        ]
    } else {
        [0, 0, 0]
    };
    let _ = env.set_long_array_region(&arr, 0, &vals);
    arr
}

#[no_mangle]
pub extern "system" fn Java_com_rustunnel_app_NativeBridge_pingServer(
    mut env: JNIEnv,
    _class: JClass,
    host: JString,
    port: jint,
) -> jlong {
    let host_s: String = match env.get_string(&host) {
        Ok(s) => s.into(),
        Err(_) => return -1,
    };
    match rt().block_on(ping_server(host_s, port as u16)) {
        Ok(ms) => ms as jlong,
        Err(_) => -1,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_rustunnel_app_NativeBridge_startTun(
    mut env: JNIEnv,
    _class: JClass,
    config_path: JString,
    tun_fd: jint,
) -> jint {
    let path_s: String = match env.get_string(&config_path) {
        Ok(s) => s.into(),
        Err(_) => return -1,
    };

    let lib_ptr = {
        let mut guard = tun_lib_slot().lock().unwrap();
        if let Some(p) = *guard {
            p as *mut libc::c_void
        } else {
            let lib_name = CString::new("libhev-socks5-tunnel.so").unwrap();
            let p = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_NOW) };
            if p.is_null() {
                return -2;
            }
            *guard = Some(p as usize);
            p
        }
    };

    let sym_name = CString::new("hev_socks5_tunnel_main_from_file").unwrap();
    let sym = unsafe { libc::dlsym(lib_ptr, sym_name.as_ptr()) };
    if sym.is_null() {
        return -3;
    }

    let main_fn: extern "C" fn(*const libc::c_char, libc::c_int) -> libc::c_int =
        unsafe { std::mem::transmute(sym) };

    std::thread::spawn(move || {
        let c_path = CString::new(path_s).unwrap();
        main_fn(c_path.as_ptr(), tun_fd);
    });

    0
}

#[no_mangle]
pub extern "system" fn Java_com_rustunnel_app_NativeBridge_stopTun(
    _env: JNIEnv,
    _class: JClass,
) {
    let guard = tun_lib_slot().lock().unwrap();
    if let Some(p) = *guard {
        let lib_ptr = p as *mut libc::c_void;
        let sym_name = CString::new("hev_socks5_tunnel_quit").unwrap();
        let sym = unsafe { libc::dlsym(lib_ptr, sym_name.as_ptr()) };
        if !sym.is_null() {
            let quit_fn: extern "C" fn() = unsafe { std::mem::transmute(sym) };
            quit_fn();
        }
    }
}

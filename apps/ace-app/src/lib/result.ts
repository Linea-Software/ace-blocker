export type Ok<T> = {
    readonly ok: true;
    readonly value: T;
};

export type Err<E> = {
    readonly ok: false;
    readonly error: E;
};

export type Result<T, E = Error> = Ok<T> | Err<E>;

export function ok(): Ok<void>;
export function ok<T>(value: T): Ok<T>;
export function ok<T>(value?: T): Ok<T> {
    return { ok: true, value: value as T };
}

export function err<E>(error: E): Err<E> {
    return { ok: false, error };
}

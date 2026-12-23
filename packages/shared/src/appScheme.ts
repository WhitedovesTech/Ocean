// Ocean runs beside Ocean. A shared scheme would let links, sign-in hand-offs and pairing
// credentials open the other app.
export const APP_SCHEME = "ocean";
export const DEV_APP_SCHEME = "ocean-dev";

export const appScheme = (development: boolean) => (development ? DEV_APP_SCHEME : APP_SCHEME);

/** Matches this app's link protocol on any channel, such as `ocean-dev:`. */
export const APP_LINK_PROTOCOL = /^ocean(?:-[a-z]+)?:$/;

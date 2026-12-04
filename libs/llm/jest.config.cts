/**
 * Test config for the llm lib.
 *
 * This lib had no test runner of its own — its request-body logic was
 * only ever exercised indirectly, through consumers that do not assert
 * on the wire shape. The thinking-effort mapping is a decision the user
 * makes, so it is covered directly here.
 */

module.exports = {
  displayName: 'llm',
  preset: '../../jest.preset.js',
  testEnvironment: 'node',
  transform: {
    '^.+\\.[tj]sx?$': ['ts-jest', { tsconfig: '<rootDir>/tsconfig.spec.json' }],
  },
  moduleNameMapper: {
    '^@prism/shared-types$': '<rootDir>/../shared-types/src/index.ts',
  },
  testMatch: ['<rootDir>/src/**/?(*.)+(spec|test).[tj]s?(x)'],
};